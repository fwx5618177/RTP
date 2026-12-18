//! Hold the checkout outside the cancellable BEGIN future. In SQLx 0.8
//! the transaction depth is incremented only after PostgreSQL replies.
//! Dropping the future earlier can leave a transaction open on the server.
use sqlx::{Connection, PgPool, Postgres, Transaction, pool::PoolConnection};

pub struct Session<'a> {
    pool: &'a PgPool,
    connection: Option<PoolConnection<Postgres>>,
    opening: bool,
}

impl<'a> Session<'a> {
    pub(super) fn new(pool: &'a PgPool) -> Self {
        Self {
            pool,
            connection: None,
            opening: false,
        }
    }

    pub async fn begin(&mut self) -> sqlx::Result<Transaction<'_, Postgres>> {
        self.begin_with(None).await
    }

    pub(super) async fn begin_with(
        &mut self,
        statement: Option<String>,
    ) -> sqlx::Result<Transaction<'_, Postgres>> {
        if self.opening {
            return Err(sqlx::Error::BeginFailed);
        }
        let connection = match &mut self.connection {
            Some(connection) => connection,
            empty => empty.insert(self.pool.acquire().await?),
        };
        self.opening = true;
        let tx = match statement {
            Some(statement) => connection.begin_with(statement).await?,
            None => connection.begin().await?,
        };
        self.opening = false;
        Ok(tx)
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // Once BEGIN is acknowledged, normal SQLx transaction drop
        // handles rollback, including cancellation while waiting on a lock.
        if self.opening
            && let Some(connection) = &mut self.connection
        {
            connection.close_on_drop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database"]
    async fn cancelling_an_in_flight_begin_does_not_recycle_an_untracked_transaction() {
        let url = std::env::var("RTP_TEST_DATABASE_URL").unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .test_before_acquire(false)
            .connect(&url)
            .await
            .unwrap();
        // A normal commit must leave the only session available for reuse.
        Session::new(&pool)
            .begin()
            .await
            .unwrap()
            .commit()
            .await
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while pool.num_idle() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Poll the already-idle connection through sending BEGIN, then
        // simulate a winning route notification before the reply is read.
        let mut opening = Session::new(&pool);
        tokio::select! {
            biased;
            _ = opening.begin() => panic!("unexpected synchronous BEGIN"),
            _ = std::future::ready(()) => {}
        }
        assert!(matches!(
            opening.begin().await,
            Err(sqlx::Error::BeginFailed)
        ));
        drop(opening);
        timeout(Duration::from_secs(2), async {
            while pool.size() != 0 && pool.num_idle() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            pool.size(),
            0,
            "recycled a connection with an unconfirmed BEGIN"
        );
        Session::new(&pool)
            .begin()
            .await
            .unwrap()
            .rollback()
            .await
            .unwrap();
    }
}
