//! Select one writer at startup and watch for other writers. Never promote or
//! move an active gateway's advisory locks onto another PostgreSQL session.
use sqlx::{
    Connection, PgConnection, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{env, io, sync::Arc, time::Duration};
use tokio::{task::JoinSet, time::timeout};

#[derive(Clone)]
struct Identity {
    query: Arc<str>,
    id: Arc<str>,
}

impl Identity {
    async fn writable(&self, conn: &mut PgConnection) -> sqlx::Result<bool> {
        let (id, writable) = sqlx::query_as::<_, (String, bool)>(&self.query)
            .fetch_one(conn)
            .await?;
        if id != self.id.as_ref() {
            return Err(sqlx::Error::Protocol(
                "database cluster identity mismatch".into(),
            ));
        }
        Ok(writable)
    }
}

// An unreachable endpoint can be an intentionally fenced former primary.
// An endpoint that replies must prove its identity, even if read-only.
async fn probe(options: &PgConnectOptions, check: &Identity) -> io::Result<bool> {
    let mut conn = match timeout(Duration::from_secs(2), PgConnection::connect_with(options)).await
    {
        Err(_) | Ok(Err(sqlx::Error::Io(_))) => return Ok(false),
        Ok(Err(_)) => return Err(io::Error::other("PostgreSQL candidate connection rejected")),
        Ok(Ok(conn)) => conn,
    };
    timeout(Duration::from_secs(1), check.writable(&mut conn))
        .await
        .map_err(|_| io::Error::other("database identity check timed out"))?
        .map_err(|_| io::Error::other("database identity or role check failed"))
}

pub(super) struct Watch {
    identity: Identity,
    others: Vec<PgConnectOptions>,
}

impl super::Store {
    pub async fn verify_lease(&self, conn: &mut PgConnection) -> sqlx::Result<()> {
        if let Some(watch) = &self.watch
            && !watch.identity.writable(conn).await?
        {
            return Err(sqlx::Error::Protocol(
                "lease database became read-only".into(),
            ));
        }
        Ok(())
    }

    // Never delay the SIP heartbeat behind an unreachable candidate. Probe
    // each alternate independently with a fresh connection (including DNS).
    pub async fn watch_writers(&self) -> io::Result<()> {
        let mut tasks = JoinSet::new();
        if let Some(watch) = &self.watch {
            for options in &watch.others {
                let check = watch.identity.clone();
                let options = options.clone();
                tasks.spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        if probe(&options, &check).await? {
                            return Err(io::Error::other("another writable database detected"));
                        }
                    }
                });
            }
        }
        match tasks.join_next().await {
            Some(result) => result.map_err(io::Error::other)?,
            None => std::future::pending().await,
        }
    }
}

pub(super) async fn connect(
    url: &str,
    query: &str,
    wait_for_writer: bool,
) -> io::Result<(PgPool, Option<Arc<Watch>>)> {
    let candidates = env::var("RTP_DATABASE_CANDIDATES");
    let id = env::var("RTP_DATABASE_CLUSTER_ID");
    if !wait_for_writer
        && matches!(candidates, Err(env::VarError::NotPresent))
        && matches!(id, Err(env::VarError::NotPresent))
    {
        return Ok((PgPool::connect(url).await.map_err(io::Error::other)?, None));
    }
    let id = id.ok().filter(|v| !v.is_empty()).ok_or_else(|| {
        io::Error::other("set RTP_DATABASE_CLUSTER_ID to the migrated database identity")
    })?;
    let mut urls: Vec<String> = match candidates {
        Err(env::VarError::NotPresent) => Vec::new(),
        _ => candidates
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .ok_or_else(|| {
                io::Error::other("RTP_DATABASE_CANDIDATES must be a JSON array of PostgreSQL URLs")
            })?,
    };
    if urls.len() > 7 {
        return Err(io::Error::other(
            "at most seven alternate PostgreSQL endpoints",
        ));
    }
    if wait_for_writer && urls.is_empty() {
        return Err(io::Error::other(
            "automatic restart requires RTP_DATABASE_CANDIDATES",
        ));
    }
    urls.insert(0, url.to_owned());
    let identity = Identity {
        query: Arc::from(query),
        id: Arc::from(id),
    };
    let mut endpoints = Vec::new();
    for candidate in urls {
        if !candidate.starts_with("postgresql://") && !candidate.starts_with("postgres://") {
            return Err(io::Error::other("expected PostgreSQL endpoint"));
        }
        let options = candidate
            .parse::<PgConnectOptions>()
            .map_err(|_| io::Error::other("invalid PostgreSQL endpoint"))?;
        endpoints.push(options);
    }
    let mut delay = Duration::from_millis(100);
    let writer = loop {
        if let Some(index) = find_writer(&endpoints, &identity).await? {
            break endpoints.swap_remove(index);
        }
        if !wait_for_writer {
            return Err(io::Error::other("no writable database endpoint"));
        }
        // No listeners or pools yet. Wait for an externally elected writer.
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(1));
    };
    let watch = Watch {
        identity: identity.clone(),
        others: endpoints,
    };
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let check = identity.clone();
            Box::pin(async move {
                if !check.writable(conn).await? {
                    return Err(sqlx::Error::Protocol(
                        "database endpoint is read-only".into(),
                    ));
                }
                Ok(())
            })
        })
        .connect_with(writer)
        .await
        .map_err(io::Error::other)?;
    Ok((pool, Some(Arc::new(watch))))
}

async fn find_writer(
    endpoints: &[PgConnectOptions],
    identity: &Identity,
) -> io::Result<Option<usize>> {
    let mut probes = JoinSet::new();
    for (index, options) in endpoints.iter().enumerate() {
        let check = identity.clone();
        let options = options.clone();
        probes.spawn(async move { Ok::<_, io::Error>((index, probe(&options, &check).await?)) });
    }
    let mut writer = None;
    while let Some(result) = probes.join_next().await {
        let (index, writable) = result.map_err(io::Error::other)??;
        if writable && writer.replace(index).is_some() {
            return Err(io::Error::other(
                "multiple writable database endpoints; refusing startup",
            ));
        }
    }
    Ok(writer)
}
