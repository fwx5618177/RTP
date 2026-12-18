//! Shared PostgreSQL pool and immutable, runtime-loaded SQL statements.
mod session;
pub use session::Session;
mod statement;
pub use statement::Statement;
mod cache;
mod import;
mod users;
mod writer;

use sqlx::PgPool;
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone)]
pub struct Store {
    pub pool: PgPool,
    watch: Option<Arc<writer::Watch>>,
    queries: Arc<BTreeMap<String, String>>,
}

#[derive(Debug)]
pub enum Error {
    Conflict,
    NotFound,
    Internal,
}

type Result<T> = std::result::Result<T, Error>;

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        match error {
            sqlx::Error::RowNotFound => Self::NotFound,
            sqlx::Error::Database(ref e) if e.code().is_some_and(|c| c.starts_with("23")) => {
                Self::Conflict
            }
            _ => {
                eprintln!("storage: {error}");
                Self::Internal
            }
        }
    }
}

fn load_sql(root: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut queries = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "sql") {
                let key = path
                    .strip_prefix(root)
                    .map_err(io::Error::other)?
                    .with_extension("");
                let name = key
                    .to_str()
                    .ok_or_else(|| io::Error::other("invalid SQL file name"))?;
                let sql = fs::read_to_string(&path)?;
                if sql.trim().is_empty() {
                    return Err(io::Error::other(format!(
                        "empty SQL file: {}",
                        path.display()
                    )));
                }
                queries.insert(name.replace(std::path::MAIN_SEPARATOR, "/"), sql);
            }
        }
    }
    for &name in Statement::FILES {
        if !queries.contains_key(name) {
            return Err(io::Error::other(format!("missing {name}.sql")));
        }
    }
    Ok(queries)
}

impl Store {
    pub fn session(&self) -> Session<'_> {
        Session::new(&self.pool)
    }

    pub async fn open(url: &str) -> io::Result<Self> {
        Self::open_gateway(url, false).await
    }

    pub async fn open_gateway(url: &str, wait_for_writer: bool) -> io::Result<Self> {
        let root = env::var_os("RTP_SQL_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| "../database/queries".into());
        let queries = load_sql(&root)
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", root.display())))?;
        let (pool, watch) =
            writer::connect(url, &queries[Statement::Writer.path()], wait_for_writer).await?;
        Ok(Self {
            pool,
            watch,
            queries: Arc::new(queries),
        })
    }

    pub async fn save_dialog<'a>(
        &self,
        executor: impl sqlx::PgExecutor<'a>,
        node: &str,
        id: &str,
        member: i64,
        checkpoint: serde_json::Value,
    ) -> Result<()> {
        let changed = sqlx::query(self.sql(Statement::SipSaveDialog))
            .bind(id)
            .bind(member)
            .bind(checkpoint)
            .bind(node)
            .execute(executor)
            .await?;
        if changed.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub fn sql(&self, statement: Statement) -> &str {
        &self.queries[statement.path()]
    }
}

// Migration jobs can run with a separate database role, without any query files.
pub async fn migrate(url: &str) -> io::Result<()> {
    use sqlx::Connection;
    use sqlx_core::migrate::Migrator;
    let path = env::var_os("RTP_MIGRATIONS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "../database/migrations".into());
    let migrations = Migrator::new(path.as_path())
        .await
        .map_err(io::Error::other)?;
    if migrations.iter().next().is_none() {
        return Err(io::Error::other(format!(
            "no migrations in {}",
            path.display()
        )));
    }
    let mut connection = sqlx::PgConnection::connect(url)
        .await
        .map_err(io::Error::other)?;
    migrations
        .run(&mut connection)
        .await
        .map_err(io::Error::other)
}
