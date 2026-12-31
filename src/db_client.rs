//! Native Database Client backend for MySQL/MariaDB, PostgreSQL, and SQLite
//! (direct TCP or via SSH tunnel).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use mysql_async::prelude::Queryable;
use rusqlite::types::ValueRef;
use serde::{Deserialize, Serialize};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const MAX_QUERY_ROWS: usize = 2000;
const DB_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DbEngine {
    Mysql,
    Postgres,
    Sqlite,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbConnectRequest {
    #[serde(default)]
    pub session_id: String,
    pub engine: DbEngine,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub use_ssh: bool,
    #[serde(default)]
    pub ssh_host: String,
    #[serde(default)]
    pub ssh_port: u16,
    #[serde(default)]
    pub ssh_username: String,
    #[serde(default)]
    pub ssh_password: String,
    #[serde(default)]
    pub ssh_fingerprint: String,
}

impl DbConnectRequest {
    pub fn validate(&self, require_session_id: bool) -> Result<()> {
        if require_session_id && self.session_id.trim().is_empty() {
            bail!("Session ID database tidak valid.");
        }
        if self.engine == DbEngine::Sqlite && self.database.trim().is_empty() {
            bail!("Masukkan path file SQLite (atau :memory:).");
        }
        if self.engine != DbEngine::Sqlite {
            if self.host.trim().is_empty() {
                bail!("Masukkan host database.");
            }
            if self.port == 0 {
                bail!("Masukkan port database yang valid.");
            }
            if self.username.trim().is_empty() {
                bail!("Masukkan username database.");
            }
            if self.use_ssh {
                if self.ssh_host.trim().is_empty() {
                    bail!("Masukkan host SSH untuk tunnel database.");
                }
                if self.ssh_username.trim().is_empty() {
                    bail!("Masukkan username SSH untuk tunnel database.");
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DbColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub pk: bool,
    #[serde(default)]
    pub fk: Option<String>,
    #[serde(default)]
    pub default_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DbTable {
    pub schema: String,
    pub name: String,
    /// `"table"` or `"view"`.
    pub kind: String,
    pub rows: i64,
    pub columns: Vec<DbColumn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbSchemaSnapshot {
    pub schemas: Vec<String>,
    pub active_schema: String,
    pub tables: Vec<DbTable>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbTestResult {
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResult {
    pub columns: Vec<String>,
    /// Database type per column, empty when the engine does not tell.
    pub column_types: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub total_rows: Option<i64>,
    pub duration_ms: u64,
    pub truncated: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StagedEdit {
    Insert {
        values: HashMap<String, serde_json::Value>,
    },
    Update {
        /// Every primary key column of the row with its value.
        key: HashMap<String, serde_json::Value>,
        changes: HashMap<String, serde_json::Value>,
    },
    Delete {
        key: HashMap<String, serde_json::Value>,
    },
}

/// Quotes a SQL identifier safely (`"` escaped as `""`). Rejects empty or NUL-containing names.
pub fn quote_ident(name: &str) -> Result<String> {
    if name.is_empty() || name.contains('\0') {
        bail!("Identifier SQL tidak valid.");
    }
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}

/// Quotes a MySQL identifier safely (`` ` `` escaped as `` `` ``).
pub fn quote_mysql_ident(name: &str) -> Result<String> {
    if name.is_empty() || name.contains('\0') {
        bail!("Identifier MySQL tidak valid.");
    }
    Ok(format!("`{}`", name.replace('`', "``")))
}

/// Returns true if the SQL could change data or server state.
///
/// SQL dialects disagree on where strings and comments end (MySQL treats `\` as an escape inside
/// quotes and needs whitespace after `--`; PostgreSQL/SQLite do not), so a single tokenizer can be
/// tricked into hiding a statement inside a "string". The text is therefore scanned under every
/// combination of those rules and is flagged if any of them finds a mutating keyword. This only
/// errs towards blocking; MySQL/PostgreSQL sessions are additionally opened read-only server-side.
pub fn is_mutating_sql(sql: &str) -> bool {
    // `SHOW CREATE TABLE` only reads, although it names a mutating keyword.
    let single = sql.trim().trim_end_matches(';');
    if !single.contains(';')
        && single
            .split_whitespace()
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("SHOW"))
    {
        return false;
    }
    [(false, false), (false, true), (true, false), (true, true)]
        .into_iter()
        .any(|(backslash_escapes, strict_dash_comment)| {
            scan_mutating_sql(sql, backslash_escapes, strict_dash_comment)
        })
}

fn scan_mutating_sql(sql: &str, backslash_escapes: bool, strict_dash_comment: bool) -> bool {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        let dash_comment = b == b'-'
            && i + 1 < len
            && bytes[i + 1] == b'-'
            && (!strict_dash_comment
                || i + 2 >= len
                || bytes[i + 2].is_ascii_whitespace()
                || bytes[i + 2].is_ascii_control());
        if dash_comment {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            i += 1;
            while i < len {
                if backslash_escapes && quote != b'`' && bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == quote {
                    if i + 1 < len && bytes[i + 1] == quote {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = sql[start..i].to_ascii_uppercase();
            if matches!(
                word.as_str(),
                "INSERT"
                    | "UPDATE"
                    | "DELETE"
                    | "REPLACE"
                    | "DROP"
                    | "ALTER"
                    | "TRUNCATE"
                    | "CREATE"
                    | "GRANT"
                    | "REVOKE"
                    | "VACUUM"
                    | "ATTACH"
                    | "DETACH"
                    | "MERGE"
                    | "COPY"
                    | "CALL"
                    | "DO"
                    | "SET"
                    | "LOAD"
                    | "RENAME"
                    | "COMMENT"
                    | "LOCK"
                    | "EXEC"
                    | "EXECUTE"
                    | "PREPARE"
                    | "REINDEX"
                    | "CLUSTER"
                    | "REFRESH"
                    | "START"
                    | "BEGIN"
                    | "OUTFILE"
                    | "DUMPFILE"
            ) {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

struct SshTunnelGuard {
    ssh_handle: Arc<russh::client::Handle<crate::SshClientHandler>>,
    forward_task: Option<JoinHandle<()>>,
}

impl SshTunnelGuard {
    async fn close(mut self) {
        if let Some(task) = self.forward_task.take() {
            task.abort();
        }
        let _ = self
            .ssh_handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}

enum ActiveSession {
    Mysql {
        conn: Arc<tokio::sync::Mutex<mysql_async::Conn>>,
        ssh_tunnel: Option<SshTunnelGuard>,
        read_only: bool,
        active_schema: Arc<tokio::sync::Mutex<String>>,
    },
    Postgres {
        client: Arc<tokio_postgres::Client>,
        ssh_handle: Option<Arc<russh::client::Handle<crate::SshClientHandler>>>,
        read_only: bool,
        active_schema: Arc<tokio::sync::Mutex<String>>,
    },
    Sqlite {
        conn: Arc<Mutex<rusqlite::Connection>>,
        read_only: bool,
    },
}

/// How to stop a running statement, without waiting for the connection it occupies.
enum Canceler {
    Mysql { opts: mysql_async::Opts, id: u32 },
    Postgres {
        token: tokio_postgres::CancelToken,
        host: String,
        port: u16,
        ssh: Option<Arc<russh::client::Handle<crate::SshClientHandler>>>,
    },
    Sqlite(rusqlite::InterruptHandle),
}

struct SessionControl {
    canceler: Canceler,
    /// Set while changes wait for the user's COMMIT or ROLLBACK.
    manual_commit: AtomicBool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TransactionAction {
    /// Every statement is saved at once; also saves what was still pending.
    Auto,
    Manual,
    Commit,
    Rollback,
}

#[derive(Default)]
pub struct DbSessions {
    sessions: Arc<tokio::sync::Mutex<HashMap<String, ActiveSession>>>,
    controls: tokio::sync::Mutex<HashMap<String, Arc<SessionControl>>>,
}

impl DbSessions {
    pub async fn test_connection(&self, req: &DbConnectRequest) -> Result<DbTestResult> {
        req.validate(false)?;
        let t0 = Instant::now();
        match req.engine {
            DbEngine::Sqlite => {
                let db_path = req.database.clone();
                let read_only = req.read_only;
                let tables = tokio::task::spawn_blocking(move || {
                    let conn = open_sqlite(&db_path, read_only)?;
                    sqlite_list_tables(&Mutex::new(conn))
                })
                .await
                .map_err(|e| anyhow!(e.to_string()))??;
                Ok(DbTestResult {
                    ok: true,
                    message: format!(
                        "SQLite terhubung ({} tabel/view, {} ms).",
                        tables.len(),
                        t0.elapsed().as_millis()
                    ),
                })
            }
            DbEngine::Postgres => {
                let (client, ssh_handle) = connect_postgres(req).await?;
                let snap = pg_list_schema_snapshot(&client, &req.database).await;
                if let Some(handle) = ssh_handle {
                    let _ = handle
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await;
                }
                let snap = snap?;
                Ok(DbTestResult {
                    ok: true,
                    message: format!(
                        "PostgreSQL terhubung ({} schema, {} tabel, {} ms).",
                        snap.schemas.len(),
                        snap.tables.len(),
                        t0.elapsed().as_millis()
                    ),
                })
            }
            DbEngine::Mysql => {
                let (mut conn, tunnel) = connect_mysql(req).await?;
                let version: Option<String> = conn.query_first("SELECT VERSION()").await.ok().flatten();
                let snap = mysql_list_schema_snapshot(&mut conn, req.database.trim()).await;
                let _ = conn.disconnect().await;
                if let Some(t) = tunnel {
                    t.close().await;
                }
                let snap = snap?;
                let ver = version.unwrap_or_else(|| "MySQL".into());
                Ok(DbTestResult {
                    ok: true,
                    message: format!(
                        "Terhubung ke {} ({} schema, {} tabel, {} ms).",
                        ver,
                        snap.schemas.len(),
                        snap.tables.len(),
                        t0.elapsed().as_millis()
                    ),
                })
            }
        }
    }

    pub async fn connect(&self, req: &DbConnectRequest) -> Result<DbSchemaSnapshot> {
        req.validate(true)?;
        let (session, snapshot, canceler) = match req.engine {
            DbEngine::Sqlite => {
                let db_path = req.database.clone();
                let read_only = req.read_only;
                let conn = tokio::task::spawn_blocking(move || open_sqlite(&db_path, read_only))
                    .await
                    .map_err(|e| anyhow!(e.to_string()))??;
                let canceler = Canceler::Sqlite(conn.get_interrupt_handle());
                let conn = Arc::new(Mutex::new(conn));
                let tables = {
                    let conn_c = conn.clone();
                    tokio::task::spawn_blocking(move || sqlite_list_tables(&conn_c))
                        .await
                        .map_err(|e| anyhow!(e.to_string()))??
                };
                let snap = DbSchemaSnapshot {
                    schemas: vec!["main".into()],
                    active_schema: "main".into(),
                    tables,
                };
                (
                    ActiveSession::Sqlite { conn, read_only },
                    snap,
                    canceler,
                )
            }
            DbEngine::Postgres => {
                let (client, ssh_handle) = connect_postgres(req).await?;
                if req.read_only {
                    client
                        .batch_execute("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
                        .await
                        .context("Gagal mengaktifkan sesi read-only PostgreSQL")?;
                }
                let snap = pg_list_schema_snapshot(&client, req.database.trim()).await?;
                let canceler = Canceler::Postgres {
                    token: client.cancel_token(),
                    host: req.host.clone(),
                    port: req.port,
                    ssh: ssh_handle.clone(),
                };
                (
                    ActiveSession::Postgres {
                        client: Arc::new(client),
                        ssh_handle,
                        read_only: req.read_only,
                        active_schema: Arc::new(tokio::sync::Mutex::new(snap.active_schema.clone())),
                    },
                    snap,
                    canceler,
                )
            }
            DbEngine::Mysql => {
                let (mut conn, ssh_tunnel) = connect_mysql(req).await?;
                if req.read_only {
                    conn.query_drop("SET SESSION TRANSACTION READ ONLY")
                        .await
                        .context("Gagal mengaktifkan sesi read-only MySQL")?;
                }
                let snap = mysql_list_schema_snapshot(&mut conn, req.database.trim()).await?;
                let canceler = Canceler::Mysql {
                    opts: conn.opts().clone(),
                    id: conn.id(),
                };
                (
                    ActiveSession::Mysql {
                        conn: Arc::new(tokio::sync::Mutex::new(conn)),
                        ssh_tunnel,
                        read_only: req.read_only,
                        active_schema: Arc::new(tokio::sync::Mutex::new(snap.active_schema.clone())),
                    },
                    snap,
                    canceler,
                )
            }
        };

        self.controls.lock().await.insert(
            req.session_id.clone(),
            Arc::new(SessionControl {
                canceler,
                manual_commit: AtomicBool::new(false),
            }),
        );
        let old = self
            .sessions
            .lock()
            .await
            .insert(req.session_id.clone(), session);
        if let Some(prev) = old {
            close_active_session(prev).await;
        }
        Ok(snapshot)
    }

    async fn control(&self, session_id: &str) -> Result<Arc<SessionControl>> {
        self.controls
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| anyhow!("Database belum terhubung."))
    }

    /// Stops the statement that is running, if any.
    pub async fn cancel(&self, session_id: &str) -> Result<()> {
        let control = self.control(session_id).await?;
        let stop = async {
            match &control.canceler {
                Canceler::Mysql { opts, id } => {
                    let mut conn = mysql_async::Conn::new(opts.clone()).await?;
                    // The statement may have ended by itself in the meantime.
                    let _ = conn.query_drop(format!("KILL QUERY {id}")).await;
                    let _ = conn.disconnect().await;
                }
                Canceler::Postgres { token, host, port, ssh } => match ssh {
                    Some(ssh) => {
                        let channel = ssh
                            .channel_open_direct_tcpip(host, u32::from(*port), "127.0.0.1", 0)
                            .await?;
                        token
                            .cancel_query_raw(channel.into_stream(), tokio_postgres::NoTls)
                            .await?;
                    }
                    None => {
                        let stream = TcpStream::connect((host.as_str(), *port)).await?;
                        token.cancel_query_raw(stream, tokio_postgres::NoTls).await?;
                    }
                },
                Canceler::Sqlite(handle) => handle.interrupt(),
            }
            Ok::<_, anyhow::Error>(())
        };
        timeout(DB_CONNECT_TIMEOUT, stop)
            .await
            .map_err(|_| anyhow!("Timeout menghentikan query."))?
            .context("Gagal menghentikan query")
    }

    /// Switches between saving every statement at once and waiting for COMMIT or ROLLBACK.
    pub async fn transaction(&self, session_id: &str, action: TransactionAction) -> Result<bool> {
        let control = self.control(session_id).await?;
        let was_manual = control.manual_commit.load(Ordering::SeqCst);
        let stays_manual = match action {
            TransactionAction::Auto => false,
            TransactionAction::Manual => true,
            _ => was_manual,
        };
        let end = match action {
            TransactionAction::Rollback => Some("ROLLBACK"),
            TransactionAction::Manual if was_manual => None,
            TransactionAction::Manual => None,
            _ => Some("COMMIT"),
        };
        if was_manual && let Some(end) = end {
            self.execute(session_id, end).await?;
        }
        if stays_manual && (end.is_some() || !was_manual) {
            self.execute(session_id, "BEGIN").await?;
        }
        control.manual_commit.store(stays_manual, Ordering::SeqCst);
        Ok(stays_manual)
    }

    /// Runs a statement of ours, which a read-only session does not have to allow.
    async fn execute(&self, session_id: &str, sql: &str) -> Result<()> {
        let guard = self.sessions.lock().await;
        let session = guard
            .get(session_id)
            .ok_or_else(|| anyhow!("Database belum terhubung."))?;
        match session {
            ActiveSession::Sqlite { conn, .. } => {
                let conn = conn.clone();
                drop(guard);
                let c = conn.lock().unwrap_or_else(|e| e.into_inner());
                // SQLite refuses to end a transaction that a failed statement already ended.
                if (sql == "BEGIN") == c.is_autocommit() {
                    c.execute_batch(sql)?;
                }
            }
            ActiveSession::Postgres { client, .. } => {
                let client = client.clone();
                drop(guard);
                client.batch_execute(sql).await?;
            }
            ActiveSession::Mysql { conn, .. } => {
                let conn = conn.clone();
                drop(guard);
                conn.lock().await.query_drop(sql).await?;
            }
        }
        Ok(())
    }

    pub async fn disconnect(&self, session_id: &str) {
        self.controls.lock().await.remove(session_id);
        if let Some(removed) = self.sessions.lock().await.remove(session_id) {
            close_active_session(removed).await;
        }
    }

    pub async fn list_tables(&self, session_id: &str) -> Result<DbSchemaSnapshot> {
        let guard = self.sessions.lock().await;
        let session = guard
            .get(session_id)
            .ok_or_else(|| anyhow!("Database belum terhubung."))?;
        match session {
            ActiveSession::Sqlite { conn, .. } => {
                let conn = conn.clone();
                drop(guard);
                let tables = tokio::task::spawn_blocking(move || sqlite_list_tables(&conn))
                    .await
                    .map_err(|e| anyhow!(e.to_string()))??;
                Ok(DbSchemaSnapshot {
                    schemas: vec!["main".into()],
                    active_schema: "main".into(),
                    tables,
                })
            }
            ActiveSession::Postgres {
                client,
                active_schema,
                ..
            } => {
                let client = client.clone();
                let current = active_schema.lock().await.clone();
                drop(guard);
                pg_list_schema_snapshot(&client, &current).await
            }
            ActiveSession::Mysql {
                conn,
                active_schema,
                ..
            } => {
                let conn = conn.clone();
                let current = active_schema.lock().await.clone();
                drop(guard);
                let mut c = conn.lock().await;
                mysql_list_schema_snapshot(&mut c, &current).await
            }
        }
    }

    pub async fn use_schema(&self, session_id: &str, schema: &str) -> Result<String> {
        let schema_trimmed = schema.trim();
        if schema_trimmed.is_empty() {
            bail!("Nama schema tidak boleh kosong.");
        }
        let guard = self.sessions.lock().await;
        let session = guard
            .get(session_id)
            .ok_or_else(|| anyhow!("Database belum terhubung."))?;
        match session {
            ActiveSession::Sqlite { .. } => Ok("main".into()),
            ActiveSession::Postgres {
                client,
                active_schema,
                ..
            } => {
                let client = client.clone();
                let active_lock = active_schema.clone();
                drop(guard);
                let qschema = quote_ident(schema_trimmed)?;
                client
                    .batch_execute(&format!("SET search_path TO {qschema}, public"))
                    .await
                    .context("Gagal mengganti schema PostgreSQL")?;
                *active_lock.lock().await = schema_trimmed.to_string();
                Ok(schema_trimmed.to_string())
            }
            ActiveSession::Mysql {
                conn,
                active_schema,
                ..
            } => {
                let conn = conn.clone();
                let active_lock = active_schema.clone();
                drop(guard);
                let qschema = quote_mysql_ident(schema_trimmed)?;
                let mut c = conn.lock().await;
                c.query_drop(format!("USE {qschema}"))
                    .await
                    .context("Gagal mengganti schema MySQL")?;
                *active_lock.lock().await = schema_trimmed.to_string();
                Ok(schema_trimmed.to_string())
            }
        }
    }

    pub async fn fetch_page(
        &self,
        session_id: &str,
        schema: &str,
        table: &str,
        offset: i64,
        limit: i64,
    ) -> Result<QueryResult> {
        let limit = limit.clamp(1, MAX_QUERY_ROWS as i64);
        let offset = offset.max(0);
        let guard = self.sessions.lock().await;
        let session = guard
            .get(session_id)
            .ok_or_else(|| anyhow!("Database belum terhubung."))?;
        match session {
            ActiveSession::Sqlite { conn, .. } => {
                let conn = conn.clone();
                let table = table.to_string();
                drop(guard);
                tokio::task::spawn_blocking(move || sqlite_fetch_page(&conn, &table, offset, limit))
                    .await
                    .map_err(|e| anyhow!(e.to_string()))?
            }
            ActiveSession::Postgres { client, .. } => {
                let client = client.clone();
                let schema = schema.to_string();
                let table = table.to_string();
                drop(guard);
                pg_fetch_page(&client, &schema, &table, offset, limit).await
            }
            ActiveSession::Mysql { conn, .. } => {
                let conn = conn.clone();
                let schema = schema.to_string();
                let table = table.to_string();
                drop(guard);
                let mut c = conn.lock().await;
                mysql_fetch_page(&mut c, &schema, &table, offset, limit).await
            }
        }
    }

    pub async fn run_query(&self, session_id: &str, sql: &str) -> Result<QueryResult> {
        let result = self.run_statement(session_id, sql).await?;
        // Typing COMMIT or ROLLBACK ends the transaction like the buttons do. MySQL also ends it
        // by itself on statements such as CREATE TABLE.
        let ended = match first_word(sql).as_str() {
            "COMMIT" | "END" | "ABORT" => true,
            "ROLLBACK" => !sql.to_ascii_uppercase().contains(" TO "),
            "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME" => {
                matches!(
                    self.control(session_id).await?.canceler,
                    Canceler::Mysql { .. }
                )
            }
            _ => false,
        };
        if ended
            && self
                .control(session_id)
                .await?
                .manual_commit
                .load(Ordering::SeqCst)
        {
            self.execute(session_id, "BEGIN").await?;
        }
        Ok(result)
    }

    async fn run_statement(&self, session_id: &str, sql: &str) -> Result<QueryResult> {
        let sql_trimmed = sql.trim();
        if sql_trimmed.is_empty() {
            bail!("Masukkan query SQL untuk dijalankan.");
        }
        let guard = self.sessions.lock().await;
        let session = guard
            .get(session_id)
            .ok_or_else(|| anyhow!("Database belum terhubung."))?;
        match session {
            ActiveSession::Sqlite { conn, read_only } => {
                if *read_only && is_mutating_sql(sql_trimmed) {
                    bail!("Koneksi ini dalam mode Read-Only. Query perubahan data diblokir.");
                }
                let conn = conn.clone();
                let sql = sql_trimmed.to_string();
                drop(guard);
                tokio::task::spawn_blocking(move || sqlite_run_query(&conn, &sql))
                    .await
                    .map_err(|e| anyhow!(e.to_string()))?
            }
            ActiveSession::Postgres {
                client, read_only, ..
            } => {
                if *read_only && is_mutating_sql(sql_trimmed) {
                    bail!("Koneksi ini dalam mode Read-Only. Query perubahan data diblokir.");
                }
                let client = client.clone();
                let sql = sql_trimmed.to_string();
                drop(guard);
                pg_text_query(&client, &sql).await
            }
            ActiveSession::Mysql {
                conn, read_only, ..
            } => {
                if *read_only && is_mutating_sql(sql_trimmed) {
                    bail!("Koneksi ini dalam mode Read-Only. Query perubahan data diblokir.");
                }
                let conn = conn.clone();
                let sql = sql_trimmed.to_string();
                drop(guard);
                let mut c = conn.lock().await;
                mysql_run_query(&mut c, &sql).await
            }
        }
    }

    pub async fn apply_edits(
        &self,
        session_id: &str,
        schema: &str,
        table: &str,
        edits: Vec<StagedEdit>,
    ) -> Result<usize> {
        if edits.is_empty() {
            return Ok(0);
        }
        // An edit without a key would change every row of the table.
        if edits.iter().any(|edit| match edit {
            StagedEdit::Insert { .. } => false,
            StagedEdit::Update { key, .. } | StagedEdit::Delete { key } => key.is_empty(),
        }) {
            bail!("Tabel tanpa primary key tidak dapat diubah lewat grid.");
        }
        let nested = self
            .control(session_id)
            .await?
            .manual_commit
            .load(Ordering::SeqCst);
        let guard = self.sessions.lock().await;
        let session = guard
            .get(session_id)
            .ok_or_else(|| anyhow!("Database belum terhubung."))?;
        match session {
            ActiveSession::Sqlite { conn, read_only } => {
                if *read_only {
                    bail!("Koneksi ini dalam mode Read-Only. Perubahan data tidak diizinkan.");
                }
                let conn = conn.clone();
                let table = table.to_string();
                drop(guard);
                tokio::task::spawn_blocking(move || sqlite_apply_edits(&conn, &table, edits))
                    .await
                    .map_err(|e| anyhow!(e.to_string()))?
            }
            ActiveSession::Postgres {
                client, read_only, ..
            } => {
                if *read_only {
                    bail!("Koneksi ini dalam mode Read-Only. Perubahan data tidak diizinkan.");
                }
                let client = client.clone();
                let schema = schema.to_string();
                let table = table.to_string();
                drop(guard);
                pg_apply_edits(&client, &schema, &table, edits, nested).await
            }
            ActiveSession::Mysql {
                conn, read_only, ..
            } => {
                if *read_only {
                    bail!("Koneksi ini dalam mode Read-Only. Perubahan data tidak diizinkan.");
                }
                let conn = conn.clone();
                let schema = schema.to_string();
                let table = table.to_string();
                drop(guard);
                let mut c = conn.lock().await;
                mysql_apply_edits(&mut c, &schema, &table, edits, nested).await
            }
        }
    }
}

fn first_word(sql: &str) -> String {
    sql.trim_start()
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_uppercase()
}

async fn close_active_session(session: ActiveSession) {
    match session {
        ActiveSession::Postgres {
            ssh_handle: Some(handle),
            ..
        } => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }
        ActiveSession::Mysql {
            conn, ssh_tunnel, ..
        } => {
            if let Ok(c) = Arc::try_unwrap(conn) {
                let _ = c.into_inner().disconnect().await;
            }
            if let Some(tunnel) = ssh_tunnel {
                tunnel.close().await;
            }
        }
        _ => {}
    }
}

// ---------- SQLite implementation ----------

fn open_sqlite(db_path: &str, read_only: bool) -> Result<rusqlite::Connection> {
    if db_path != ":memory:" && !Path::new(db_path).exists() && read_only {
        bail!("File SQLite tidak ditemukan: {db_path}");
    }
    let flags = if read_only {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let conn = if db_path == ":memory:" {
        rusqlite::Connection::open_in_memory()
    } else {
        rusqlite::Connection::open_with_flags(db_path, flags)
    }
    .with_context(|| format!("Gagal membuka SQLite '{db_path}'"))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    Ok(conn)
}

/// JavaScript rounds whole numbers beyond 2^53, which would make a row's key name another row.
fn int_to_json(value: i64) -> serde_json::Value {
    const EXACT: u64 = 1 << 53;
    if value.unsigned_abs() > EXACT {
        serde_json::Value::String(value.to_string())
    } else {
        serde_json::json!(value)
    }
}

fn sqlite_val_to_json(val: ValueRef<'_>) -> serde_json::Value {
    match val {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => int_to_json(i),
        ValueRef::Real(f) => serde_json::json!(f),
        ValueRef::Text(bytes) => {
            serde_json::Value::String(String::from_utf8_lossy(bytes).into_owned())
        }
        ValueRef::Blob(bytes) => {
            serde_json::Value::String(format!("<blob {} bytes>", bytes.len()))
        }
    }
}

fn json_to_sqlite_val(v: &serde_json::Value) -> rusqlite::types::Value {
    match v {
        serde_json::Value::Null => rusqlite::types::Value::Null,
        serde_json::Value::Bool(b) => rusqlite::types::Value::Integer(if *b { 1 } else { 0 }),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                rusqlite::types::Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                rusqlite::types::Value::Real(f)
            } else {
                rusqlite::types::Value::Text(n.to_string())
            }
        }
        serde_json::Value::String(s) => rusqlite::types::Value::Text(s.clone()),
        other => rusqlite::types::Value::Text(other.to_string()),
    }
}

fn sqlite_list_tables(conn: &Mutex<rusqlite::Connection>) -> Result<Vec<DbTable>> {
    let c = conn.lock().unwrap_or_else(|e| e.into_inner());
    let mut stmt = c
        .prepare(
            "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .context("Gagal membaca daftar tabel SQLite")?;
    let pairs: Vec<(String, String)> = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .context("Gagal query sqlite_master")?
        .filter_map(Result::ok)
        .collect();
    drop(stmt);

    let mut out = Vec::with_capacity(pairs.len());
    for (name, kind) in pairs {
        let qname = quote_ident(&name)?;
        let rows: i64 = c
            .query_row(&format!("SELECT COUNT(*) FROM {qname}"), [], |r| r.get(0))
            .unwrap_or(0);
        let mut fk_map: HashMap<String, String> = HashMap::new();
        if let Ok(mut fstmt) = c.prepare(&format!("PRAGMA foreign_key_list({qname})"))
            && let Ok(iter) = fstmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(3)?,
                    format!("{}.{}", r.get::<_, String>(2)?, r.get::<_, String>(4)?),
                ))
            })
        {
            for (from_col, target) in iter.filter_map(Result::ok) {
                fk_map.insert(from_col, target);
            }
        }
        let mut pstmt = c
            .prepare(&format!("PRAGMA table_info({qname})"))
            .context("Gagal membaca PRAGMA table_info")?;
        let columns: Vec<DbColumn> = pstmt
            .query_map([], |r| {
                let col_name = r.get::<_, String>(1)?;
                let fk = fk_map.get(&col_name).cloned();
                let default_value: Option<String> = r.get(4).ok().flatten();
                Ok(DbColumn {
                    name: col_name,
                    data_type: r.get::<_, String>(2)?,
                    nullable: r.get::<_, i64>(3)? == 0,
                    pk: r.get::<_, i64>(5)? > 0,
                    fk,
                    default_value,
                })
            })
            .context("Gagal memetakan kolom SQLite")?
            .filter_map(Result::ok)
            .collect();
        out.push(DbTable {
            schema: "main".into(),
            name,
            kind,
            rows,
            columns,
        });
    }
    Ok(out)
}

fn sqlite_fetch_page(
    conn: &Mutex<rusqlite::Connection>,
    table: &str,
    offset: i64,
    limit: i64,
) -> Result<QueryResult> {
    let t0 = Instant::now();
    let c = conn.lock().unwrap_or_else(|e| e.into_inner());
    let qname = quote_ident(table)?;
    let total_rows: i64 = c
        .query_row(&format!("SELECT COUNT(*) FROM {qname}"), [], |r| r.get(0))
        .context("Gagal menghitung jumlah baris SQLite")?;
    let mut stmt = c
        .prepare(&format!("SELECT * FROM {qname} LIMIT ?1 OFFSET ?2"))
        .context("Gagal query halaman SQLite")?;
    let columns: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
    let col_count = columns.len();
    let mut rows_iter = stmt
        .query(rusqlite::params![limit, offset])
        .context("Gagal membaca baris SQLite")?;
    let mut rows = Vec::new();
    while let Some(row) = rows_iter.next().context("Gagal membaca baris SQLite")? {
        let mut vals = Vec::with_capacity(col_count);
        for i in 0..col_count {
            vals.push(sqlite_val_to_json(row.get_ref(i)?));
        }
        rows.push(vals);
    }
    Ok(QueryResult {
        columns,
        column_types: Vec::new(),
        rows,
        total_rows: Some(total_rows),
        duration_ms: t0.elapsed().as_millis() as u64,
        truncated: false,
        message: None,
    })
}

fn sqlite_run_query(conn: &Mutex<rusqlite::Connection>, sql: &str) -> Result<QueryResult> {
    let t0 = Instant::now();
    let c = conn.lock().unwrap_or_else(|e| e.into_inner());
    let mut stmt = c.prepare(sql).context("Query SQLite tidak valid")?;
    let col_count = stmt.column_count();
    if col_count == 0 {
        drop(stmt);
        let affected = c.execute(sql, []).context("Gagal eksekusi query SQLite")?;
        return Ok(QueryResult {
            columns: Vec::new(),
            column_types: Vec::new(),
            rows: Vec::new(),
            total_rows: Some(affected as i64),
            duration_ms: t0.elapsed().as_millis() as u64,
            truncated: false,
            message: Some(format!("{affected} baris terpengaruh.")),
        });
    }

    let columns: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
    let mut rows_iter = stmt.query([]).context("Gagal menjalankan query SQLite")?;
    let mut rows = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows_iter.next().context("Gagal membaca hasil SQLite")? {
        if rows.len() >= MAX_QUERY_ROWS {
            truncated = true;
            break;
        }
        let mut vals = Vec::with_capacity(col_count);
        for i in 0..col_count {
            vals.push(sqlite_val_to_json(row.get_ref(i)?));
        }
        rows.push(vals);
    }
    let count = rows.len() as i64;
    Ok(QueryResult {
        columns,
        column_types: Vec::new(),
        rows,
        total_rows: Some(count),
        duration_ms: t0.elapsed().as_millis() as u64,
        truncated,
        message: if truncated {
            Some(format!("Menampilkan {MAX_QUERY_ROWS} baris pertama."))
        } else {
            None
        },
    })
}

fn sqlite_key_filter(
    key: &HashMap<String, serde_json::Value>,
    params: &mut Vec<rusqlite::types::Value>,
) -> Result<String> {
    let mut parts = Vec::with_capacity(key.len());
    for (column, value) in key {
        params.push(json_to_sqlite_val(value));
        parts.push(format!("{} IS ?{}", quote_ident(column)?, params.len()));
    }
    Ok(parts.join(" AND "))
}

fn sqlite_apply_edits(
    conn: &Mutex<rusqlite::Connection>,
    table: &str,
    edits: Vec<StagedEdit>,
) -> Result<usize> {
    let mut c = conn.lock().unwrap_or_else(|e| e.into_inner());
    let qtable = quote_ident(table)?;
    // Unlike a transaction, a savepoint may also be opened inside the user's own.
    let tx = c.savepoint().context("Gagal memulai transaksi SQLite")?;
    let mut affected = 0usize;

    for edit in edits {
        match edit {
            StagedEdit::Insert { values } => {
                if values.is_empty() {
                    continue;
                }
                let mut cols = Vec::with_capacity(values.len());
                let mut placeholders = Vec::with_capacity(values.len());
                let mut params: Vec<rusqlite::types::Value> = Vec::with_capacity(values.len());
                for (idx, (k, v)) in values.iter().enumerate() {
                    cols.push(quote_ident(k)?);
                    placeholders.push(format!("?{}", idx + 1));
                    params.push(json_to_sqlite_val(v));
                }
                let sql = format!(
                    "INSERT INTO {qtable} ({}) VALUES ({})",
                    cols.join(", "),
                    placeholders.join(", ")
                );
                let n = tx
                    .execute(&sql, rusqlite::params_from_iter(params))
                    .context("Insert SQLite gagal")?;
                affected += n;
            }
            StagedEdit::Update { key, changes } => {
                if changes.is_empty() {
                    continue;
                }
                let mut sets = Vec::with_capacity(changes.len());
                let mut params: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(changes.len() + key.len());
                for (idx, (k, v)) in changes.iter().enumerate() {
                    sets.push(format!("{} = ?{}", quote_ident(k)?, idx + 1));
                    params.push(json_to_sqlite_val(v));
                }
                let filter = sqlite_key_filter(&key, &mut params)?;
                let sql = format!("UPDATE {qtable} SET {} WHERE {filter}", sets.join(", "));
                let n = tx
                    .execute(&sql, rusqlite::params_from_iter(params))
                    .context("Update SQLite gagal")?;
                affected += n;
            }
            StagedEdit::Delete { key } => {
                let mut params = Vec::with_capacity(key.len());
                let filter = sqlite_key_filter(&key, &mut params)?;
                let sql = format!("DELETE FROM {qtable} WHERE {filter}");
                let n = tx
                    .execute(&sql, rusqlite::params_from_iter(params))
                    .context("Delete SQLite gagal")?;
                affected += n;
            }
        }
    }

    tx.commit().context("Commit transaksi SQLite gagal")?;
    Ok(affected)
}

// ---------- PostgreSQL implementation (direct TCP or via SSH tunnel) ----------

async fn connect_postgres(
    req: &DbConnectRequest,
) -> Result<(
    tokio_postgres::Client,
    Option<Arc<russh::client::Handle<crate::SshClientHandler>>>,
)> {
    let db_name = if req.database.trim().is_empty() {
        "postgres"
    } else {
        req.database.trim()
    };
    let mut pg = tokio_postgres::Config::new();
    pg.host(&req.host)
        .port(req.port)
        .user(&req.username)
        .dbname(db_name);
    if !req.password.is_empty() {
        pg.password(&req.password);
    }

    if req.use_ssh {
        let ssh_port = if req.ssh_port == 0 { 22 } else { req.ssh_port };
        let (handle, _) = crate::open_ssh_client(
            &req.ssh_host,
            ssh_port,
            &req.ssh_username,
            &req.ssh_password,
            &req.ssh_fingerprint,
        )
        .await?;
        let handle = Arc::new(handle);
        let channel = timeout(
            DB_CONNECT_TIMEOUT,
            handle.channel_open_direct_tcpip(&req.host, u32::from(req.port), "127.0.0.1", 0),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "Timeout membuka tunnel SSH ke PostgreSQL {}:{}.",
                req.host,
                req.port
            )
        })?
        .context("Gagal membuka tunnel SSH ke PostgreSQL")?;
        let stream = channel.into_stream();
        let (client, connection) = timeout(
            DB_CONNECT_TIMEOUT,
            pg.connect_raw(stream, tokio_postgres::NoTls),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "Timeout autentikasi PostgreSQL {}:{} lewat SSH.",
                req.host,
                req.port
            )
        })?
        .context("Koneksi PostgreSQL lewat SSH gagal")?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok((client, Some(handle)))
    } else {
        let stream = timeout(
            DB_CONNECT_TIMEOUT,
            TcpStream::connect((req.host.as_str(), req.port)),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "Timeout menghubungi PostgreSQL di {}:{}.",
                req.host,
                req.port
            )
        })?
        .with_context(|| {
            format!(
                "Tidak dapat menghubungi PostgreSQL di {}:{}",
                req.host, req.port
            )
        })?;
        let (client, connection) = timeout(
            DB_CONNECT_TIMEOUT,
            pg.connect_raw(stream, tokio_postgres::NoTls),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "Timeout autentikasi PostgreSQL di {}:{}.",
                req.host,
                req.port
            )
        })?
        .context("Koneksi PostgreSQL gagal")?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok((client, None))
    }
}

/// Runs one statement in the text protocol, where every type can be shown the way psql does. The
/// binary one would need a decoder per type.
async fn pg_text_query(client: &tokio_postgres::Client, sql: &str) -> Result<QueryResult> {
    use tokio_postgres::SimpleQueryMessage;
    use tokio_postgres::types::Type;
    let t0 = Instant::now();
    // Only the types come from here; statements that cannot be prepared go without.
    let types: Vec<Type> = match first_word(sql).as_str() {
        "SELECT" | "WITH" | "VALUES" | "TABLE" => client
            .prepare(sql)
            .await
            .map(|statement| statement.columns().iter().map(|c| c.type_().clone()).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let messages = client.simple_query(sql).await.map_err(pg_error)?;
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    let mut count = 0usize;
    let mut affected = 0u64;
    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(description) => {
                columns = description.iter().map(|c| c.name().to_string()).collect();
                rows.clear();
                count = 0;
            }
            SimpleQueryMessage::Row(row) => {
                count += 1;
                if rows.len() < MAX_QUERY_ROWS {
                    rows.push(
                        (0..row.len())
                            .map(|index| pg_text_to_json(row.get(index), types.get(index)))
                            .collect(),
                    );
                }
            }
            SimpleQueryMessage::CommandComplete(done) => affected = done,
            _ => {}
        }
    }
    let truncated = count > rows.len();
    Ok(QueryResult {
        column_types: if types.len() == columns.len() {
            types.iter().map(|ty| ty.name().to_string()).collect()
        } else {
            Vec::new()
        },
        total_rows: Some(if columns.is_empty() { affected as i64 } else { count as i64 }),
        duration_ms: t0.elapsed().as_millis() as u64,
        truncated,
        message: if columns.is_empty() {
            Some(format!("{affected} baris terpengaruh."))
        } else if truncated {
            Some(format!("Menampilkan {MAX_QUERY_ROWS} baris pertama."))
        } else {
            None
        },
        columns,
        rows,
    })
}

fn pg_text_to_json(
    text: Option<&str>,
    ty: Option<&tokio_postgres::types::Type>,
) -> serde_json::Value {
    use tokio_postgres::types::Type;
    let Some(text) = text else {
        return serde_json::Value::Null;
    };
    let typed = match ty {
        Some(&Type::BOOL) => Some(serde_json::Value::Bool(text == "t")),
        Some(&(Type::INT2 | Type::INT4 | Type::INT8 | Type::OID)) => {
            text.parse::<i64>().ok().map(int_to_json)
        }
        // NaN and Infinity have no JSON number and stay text.
        Some(&(Type::FLOAT4 | Type::FLOAT8)) => text
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number),
        _ => None,
    };
    typed.unwrap_or_else(|| serde_json::Value::String(text.to_string()))
}

/// The server's own explanation, which the library's short text leaves out.
fn pg_error(error: tokio_postgres::Error) -> anyhow::Error {
    match error.as_db_error() {
        Some(db) => {
            let mut text = format!("Query PostgreSQL gagal: {}", db.message());
            for more in [db.detail(), db.hint()].into_iter().flatten() {
                text.push_str(&format!(" ({more})"));
            }
            anyhow!(text)
        }
        None => anyhow!("Query PostgreSQL gagal: {error}"),
    }
}

async fn pg_list_schema_snapshot(
    client: &tokio_postgres::Client,
    preferred_schema: &str,
) -> Result<DbSchemaSnapshot> {
    let schema_rows = client
        .query(
            "SELECT nspname FROM pg_catalog.pg_namespace \
             WHERE nspname NOT IN ('pg_catalog', 'information_schema') \
               AND nspname NOT LIKE 'pg_toast%' \
               AND nspname NOT LIKE 'pg_temp%' \
             ORDER BY nspname",
            &[],
        )
        .await
        .context("Gagal membaca daftar schema PostgreSQL")?;
    let schemas: Vec<String> = schema_rows.into_iter().map(|r| r.get(0)).collect();

    let table_rows = client
        .query(
            "SELECT n.nspname, c.relname, \
                    CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'view' ELSE 'table' END, \
                    GREATEST(c.reltuples::bigint, 0) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p', 'v', 'm') \
               AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
               AND n.nspname NOT LIKE 'pg_toast%' \
             ORDER BY n.nspname, c.relname",
            &[],
        )
        .await
        .context("Gagal membaca daftar tabel PostgreSQL")?;

    let col_rows = client
        .query(
            "SELECT n.nspname, c.relname, a.attname, \
                    pg_catalog.format_type(a.atttypid, a.atttypmod), \
                    NOT a.attnotnull, \
                    COALESCE(pk.is_pk, false), \
                    fk.target, \
                    pg_get_expr(ad.adbin, ad.adrelid) \
             FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
             LEFT JOIN LATERAL ( \
                SELECT true AS is_pk \
                FROM pg_catalog.pg_constraint con \
                WHERE con.conrelid = c.oid AND con.contype = 'p' AND a.attnum = ANY(con.conkey) \
                LIMIT 1 \
             ) pk ON true \
             LEFT JOIN LATERAL ( \
                SELECT fc.relname || '.' || fa.attname AS target \
                FROM pg_catalog.pg_constraint con \
                JOIN pg_catalog.pg_class fc ON fc.oid = con.confrelid \
                JOIN pg_catalog.pg_attribute fa ON fa.attrelid = con.confrelid AND fa.attnum = con.confkey[1] \
                WHERE con.conrelid = c.oid AND con.contype = 'f' AND a.attnum = ANY(con.conkey) \
                LIMIT 1 \
             ) fk ON true \
             WHERE a.attnum > 0 AND NOT a.attisdropped \
               AND c.relkind IN ('r', 'p', 'v', 'm') \
               AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
               AND n.nspname NOT LIKE 'pg_toast%' \
             ORDER BY n.nspname, c.relname, a.attnum",
            &[],
        )
        .await
        .context("Gagal membaca metadata kolom PostgreSQL")?;

    let mut cols_by_table: HashMap<(String, String), Vec<DbColumn>> = HashMap::new();
    for r in col_rows {
        let schema: String = r.get(0);
        let rel: String = r.get(1);
        cols_by_table
            .entry((schema, rel))
            .or_default()
            .push(DbColumn {
                name: r.get(2),
                data_type: r.get(3),
                nullable: r.get(4),
                pk: r.get(5),
                fk: r.get(6),
                default_value: r.get(7),
            });
    }

    let mut tables = Vec::with_capacity(table_rows.len());
    for r in table_rows {
        let schema: String = r.get(0);
        let name: String = r.get(1);
        let kind: String = r.get(2);
        let rows: i64 = r.get(3);
        let columns = cols_by_table
            .remove(&(schema.clone(), name.clone()))
            .unwrap_or_default();
        tables.push(DbTable {
            schema,
            name,
            kind,
            rows,
            columns,
        });
    }

    let active_schema = if !preferred_schema.is_empty() && schemas.iter().any(|s| s == preferred_schema)
    {
        preferred_schema.to_string()
    } else if schemas.iter().any(|s| s == "public") {
        "public".into()
    } else {
        schemas.first().cloned().unwrap_or_default()
    };

    Ok(DbSchemaSnapshot {
        schemas,
        active_schema,
        tables,
    })
}

async fn pg_fetch_page(
    client: &tokio_postgres::Client,
    schema: &str,
    table: &str,
    offset: i64,
    limit: i64,
) -> Result<QueryResult> {
    let t0 = Instant::now();
    let qname = format!("{}.{}", quote_ident(schema)?, quote_ident(table)?);
    let total_rows: i64 = client
        .query_one(&format!("SELECT COUNT(*) FROM {qname}"), &[])
        .await
        .map(|r| r.get(0))
        .unwrap_or(0);
    let page = pg_text_query(
        client,
        &format!("SELECT * FROM {qname} LIMIT {limit} OFFSET {offset}"),
    )
    .await?;
    Ok(QueryResult {
        total_rows: Some(total_rows),
        duration_ms: t0.elapsed().as_millis() as u64,
        ..page
    })
}

/// A value as an untyped literal, which PostgreSQL converts to the type of its column.
fn pg_literal(v: &serde_json::Value) -> String {
    let text = match v {
        serde_json::Value::Null => return "NULL".into(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let quoted = text.replace('\'', "''");
    if quoted.contains('\\') {
        format!("E'{}'", quoted.replace('\\', "\\\\"))
    } else {
        format!("'{quoted}'")
    }
}

fn pg_key_filter(key: &HashMap<String, serde_json::Value>) -> Result<String> {
    let parts = key
        .iter()
        .map(|(column, value)| Ok(format!("{} = {}", quote_ident(column)?, pg_literal(value))))
        .collect::<Result<Vec<_>>>()?;
    Ok(parts.join(" AND "))
}

async fn pg_apply_edits(
    client: &tokio_postgres::Client,
    schema: &str,
    table: &str,
    edits: Vec<StagedEdit>,
    nested: bool,
) -> Result<usize> {
    let qname = format!("{}.{}", quote_ident(schema)?, quote_ident(table)?);
    let (begin, commit, rollback) = edit_transaction(nested);
    let mut statements = Vec::with_capacity(edits.len());
    for edit in edits {
        match edit {
            StagedEdit::Insert { values } if values.is_empty() => {}
            StagedEdit::Insert { values } => {
                let mut cols = Vec::with_capacity(values.len());
                let mut literals = Vec::with_capacity(values.len());
                for (k, v) in &values {
                    cols.push(quote_ident(k)?);
                    literals.push(pg_literal(v));
                }
                statements.push(format!(
                    "INSERT INTO {qname} ({}) VALUES ({})",
                    cols.join(", "),
                    literals.join(", ")
                ));
            }
            StagedEdit::Update { changes, .. } if changes.is_empty() => {}
            StagedEdit::Update { key, changes } => {
                let sets = changes
                    .iter()
                    .map(|(k, v)| Ok(format!("{} = {}", quote_ident(k)?, pg_literal(v))))
                    .collect::<Result<Vec<_>>>()?;
                statements.push(format!(
                    "UPDATE {qname} SET {} WHERE {}",
                    sets.join(", "),
                    pg_key_filter(&key)?
                ));
            }
            StagedEdit::Delete { key } => {
                statements.push(format!("DELETE FROM {qname} WHERE {}", pg_key_filter(&key)?));
            }
        }
    }

    client.batch_execute(begin).await.map_err(pg_error)?;
    let mut affected = 0usize;
    for statement in statements {
        match client.execute(&statement, &[]).await {
            Ok(count) => affected += count as usize,
            Err(error) => {
                let _ = client.batch_execute(rollback).await;
                return Err(pg_error(error));
            }
        }
    }
    client.batch_execute(commit).await.map_err(pg_error)?;
    Ok(affected)
}

/// How grid edits begin, are kept and are undone: together, and within the user's own
/// transaction if there is one.
fn edit_transaction(nested: bool) -> (&'static str, &'static str, &'static str) {
    if nested {
        (
            "SAVEPOINT shellcrab_edit",
            "RELEASE SAVEPOINT shellcrab_edit",
            "ROLLBACK TO SAVEPOINT shellcrab_edit",
        )
    } else {
        ("BEGIN", "COMMIT", "ROLLBACK")
    }
}

// ---------- MySQL / MariaDB implementation (direct TCP or via SSH tunnel) ----------

async fn connect_mysql(
    req: &DbConnectRequest,
) -> Result<(mysql_async::Conn, Option<SshTunnelGuard>)> {
    let mut ssh_tunnel: Option<SshTunnelGuard> = None;
    let (target_host, target_port) = if req.use_ssh {
        let ssh_port = if req.ssh_port == 0 { 22 } else { req.ssh_port };
        let (handle, _) = crate::open_ssh_client(
            &req.ssh_host,
            ssh_port,
            &req.ssh_username,
            &req.ssh_password,
            &req.ssh_fingerprint,
        )
        .await?;
        let handle = Arc::new(handle);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("Gagal membuat loopback tunnel untuk MySQL")?;
        let local_port = listener.local_addr()?.port();
        let remote_host = req.host.clone();
        let remote_port = req.port;
        let handle_c = handle.clone();
        let forward_task = tokio::spawn(async move {
            while let Ok((mut local_stream, _)) = listener.accept().await {
                let h = handle_c.clone();
                let rh = remote_host.clone();
                tokio::spawn(async move {
                    if let Ok(channel) = h
                        .channel_open_direct_tcpip(rh, u32::from(remote_port), "127.0.0.1", 0)
                        .await
                    {
                        let mut remote_stream = channel.into_stream();
                        let _ = copy_bidirectional(&mut local_stream, &mut remote_stream).await;
                    }
                });
            }
        });
        ssh_tunnel = Some(SshTunnelGuard {
            ssh_handle: handle,
            forward_task: Some(forward_task),
        });
        ("127.0.0.1".to_string(), local_port)
    } else {
        (req.host.clone(), req.port)
    };

    let mut builder = mysql_async::OptsBuilder::default()
        .ip_or_hostname(target_host)
        .tcp_port(target_port)
        .user(Some(req.username.trim()))
        .pass(if req.password.is_empty() {
            None
        } else {
            Some(req.password.as_str())
        });
    if !req.database.trim().is_empty() {
        builder = builder.db_name(Some(req.database.trim()));
    }

    let opts = mysql_async::Opts::from(builder);
    let conn_res = timeout(DB_CONNECT_TIMEOUT, mysql_async::Conn::new(opts)).await;
    let conn = match conn_res {
        Ok(Ok(c)) => c,
        Ok(Err(err)) => {
            if let Some(t) = ssh_tunnel {
                t.close().await;
            }
            return Err(match err {
                mysql_async::Error::Io(_) => anyhow!(
                    "Tidak dapat menghubungi MySQL di {}:{}{}. Periksa host dan port, dan pastikan server MySQL menyala. ({err})",
                    req.host,
                    req.port,
                    if req.use_ssh { " lewat SSH" } else { "" },
                ),
                err => anyhow!("Koneksi MySQL gagal: {err}"),
            });
        }
        Err(_) => {
            if let Some(t) = ssh_tunnel {
                t.close().await;
            }
            bail!(
                "Timeout menghubungi MySQL di {}:{}.",
                req.host,
                req.port
            );
        }
    };
    Ok((conn, ssh_tunnel))
}

fn mysql_val_to_json(val: mysql_async::Value) -> serde_json::Value {
    match val {
        mysql_async::Value::NULL => serde_json::Value::Null,
        mysql_async::Value::Int(i) => int_to_json(i),
        mysql_async::Value::UInt(u) => i64::try_from(u)
            .map(int_to_json)
            .unwrap_or_else(|_| serde_json::Value::String(u.to_string())),
        mysql_async::Value::Float(f) => serde_json::json!(f),
        mysql_async::Value::Double(d) => serde_json::json!(d),
        mysql_async::Value::Bytes(bytes) => match String::from_utf8(bytes) {
            Ok(s) => serde_json::Value::String(s),
            Err(err) => {
                let len = err.into_bytes().len();
                serde_json::Value::String(format!("<blob {len} bytes>"))
            }
        },
        mysql_async::Value::Date(y, m, d, hh, mm, ss, us) => {
            if hh == 0 && mm == 0 && ss == 0 && us == 0 {
                serde_json::Value::String(format!("{y:04}-{m:02}-{d:02}"))
            } else {
                serde_json::Value::String(format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}"))
            }
        }
        mysql_async::Value::Time(neg, d, hh, mm, ss, _us) => {
            let sign = if neg { "-" } else { "" };
            let total_h = u32::from(d) * 24 + u32::from(hh);
            serde_json::Value::String(format!("{sign}{total_h:02}:{mm:02}:{ss:02}"))
        }
    }
}

fn json_to_mysql_val(v: &serde_json::Value) -> mysql_async::Value {
    match v {
        serde_json::Value::Null => mysql_async::Value::NULL,
        serde_json::Value::Bool(b) => mysql_async::Value::Int(if *b { 1 } else { 0 }),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                mysql_async::Value::Int(i)
            } else if let Some(u) = n.as_u64() {
                mysql_async::Value::UInt(u)
            } else if let Some(f) = n.as_f64() {
                mysql_async::Value::Double(f)
            } else {
                mysql_async::Value::Bytes(n.to_string().into_bytes())
            }
        }
        serde_json::Value::String(s) => mysql_async::Value::Bytes(s.as_bytes().to_vec()),
        other => mysql_async::Value::Bytes(other.to_string().into_bytes()),
    }
}

async fn mysql_list_schema_snapshot(
    conn: &mut mysql_async::Conn,
    preferred_schema: &str,
) -> Result<DbSchemaSnapshot> {
    let schema_rows: Vec<String> = conn
        .query(
            "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA \
             WHERE SCHEMA_NAME NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') \
             ORDER BY SCHEMA_NAME",
        )
        .await
        .context("Gagal membaca daftar schema MySQL")?;

    let table_rows: Vec<(String, String, String, i64)> = conn
        .query(
            "SELECT TABLE_SCHEMA, TABLE_NAME, \
                    CASE WHEN TABLE_TYPE = 'VIEW' THEN 'view' ELSE 'table' END, \
                    COALESCE(TABLE_ROWS, 0) \
             FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') \
             ORDER BY TABLE_SCHEMA, TABLE_NAME",
        )
        .await
        .context("Gagal membaca daftar tabel MySQL")?;

    let col_rows: Vec<(String, String, String, String, String, String, Option<String>)> = conn
        .query(
            "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_KEY, COLUMN_DEFAULT \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') \
             ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION",
        )
        .await
        .context("Gagal membaca metadata kolom MySQL")?;

    let fk_rows: Vec<(String, String, String, String, String)> = conn
        .query(
            "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
             FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') \
               AND REFERENCED_TABLE_NAME IS NOT NULL",
        )
        .await
        .unwrap_or_default();

    let mut fk_map: HashMap<(String, String, String), String> = HashMap::new();
    for (schema, table, col, ref_table, ref_col) in fk_rows {
        fk_map.insert((schema, table, col), format!("{ref_table}.{ref_col}"));
    }

    let mut cols_by_table: HashMap<(String, String), Vec<DbColumn>> = HashMap::new();
    for (schema, table, name, data_type, is_nullable, col_key, default_value) in col_rows {
        let fk = fk_map.remove(&(schema.clone(), table.clone(), name.clone()));
        cols_by_table
            .entry((schema, table))
            .or_default()
            .push(DbColumn {
                name,
                data_type,
                nullable: is_nullable.eq_ignore_ascii_case("YES"),
                pk: col_key.eq_ignore_ascii_case("PRI"),
                fk,
                default_value,
            });
    }

    let mut tables = Vec::with_capacity(table_rows.len());
    for (schema, name, kind, rows) in table_rows {
        let columns = cols_by_table
            .remove(&(schema.clone(), name.clone()))
            .unwrap_or_default();
        tables.push(DbTable {
            schema,
            name,
            kind,
            rows,
            columns,
        });
    }

    let active_schema = if !preferred_schema.is_empty()
        && schema_rows.iter().any(|s| s == preferred_schema)
    {
        preferred_schema.to_string()
    } else {
        schema_rows.first().cloned().unwrap_or_default()
    };

    Ok(DbSchemaSnapshot {
        schemas: schema_rows,
        active_schema,
        tables,
    })
}

fn mysql_type_name(column: &mysql_async::Column) -> String {
    let name = format!("{:?}", column.column_type());
    let name = name.trim_start_matches("MYSQL_TYPE_").to_ascii_lowercase();
    // The protocol calls text a blob too; only the binary character set tells them apart.
    const BINARY: u16 = 63;
    match name.as_str() {
        "tiny" => "tinyint".into(),
        "short" => "smallint".into(),
        "long" => "int".into(),
        "longlong" => "bigint".into(),
        "int24" => "mediumint".into(),
        "newdecimal" => "decimal".into(),
        "blob" | "tiny_blob" | "medium_blob" | "long_blob" if column.character_set() != BINARY => "text".into(),
        "var_string" | "string" if column.character_set() == BINARY => "binary".into(),
        "var_string" => "varchar".into(),
        "string" => "char".into(),
        _ => name,
    }
}

/// A row as JSON. BIT columns arrive as raw bytes and are shown as the number they hold.
fn mysql_row_to_json(row: mysql_async::Row) -> Vec<serde_json::Value> {
    use mysql_async::consts::ColumnType::MYSQL_TYPE_BIT;
    let columns = row.columns();
    row.unwrap()
        .into_iter()
        .zip(columns.iter())
        .map(|(value, column)| match value {
            mysql_async::Value::Bytes(bytes) if column.column_type() == MYSQL_TYPE_BIT => {
                let number = bytes.iter().fold(0u64, |sum, byte| (sum << 8) | u64::from(*byte));
                mysql_val_to_json(mysql_async::Value::UInt(number))
            }
            value => mysql_val_to_json(value),
        })
        .collect()
}

async fn mysql_fetch_page(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
    offset: i64,
    limit: i64,
) -> Result<QueryResult> {
    let t0 = Instant::now();
    let qname = if schema.is_empty() {
        quote_mysql_ident(table)?
    } else {
        format!("{}.{}", quote_mysql_ident(schema)?, quote_mysql_ident(table)?)
    };
    let total_rows: i64 = conn
        .query_first(format!("SELECT COUNT(*) FROM {qname}"))
        .await
        .context("Gagal menghitung baris MySQL")?
        .unwrap_or(0);

    let mut result = conn
        .query_iter(format!("SELECT * FROM {qname} LIMIT {limit} OFFSET {offset}"))
        .await
        .context("Gagal membaca tabel MySQL")?;
    let columns: Vec<String> = result
        .columns_ref()
        .iter()
        .map(|c| c.name_str().into_owned())
        .collect();
    let column_types = result.columns_ref().iter().map(mysql_type_name).collect();
    let raw_rows: Vec<mysql_async::Row> = result
        .collect()
        .await
        .context("Gagal mengambil baris MySQL")?;
    let mut rows = Vec::with_capacity(raw_rows.len());
    for r in raw_rows {
        rows.push(mysql_row_to_json(r));
    }
    Ok(QueryResult {
        columns,
        column_types,
        rows,
        total_rows: Some(total_rows),
        duration_ms: t0.elapsed().as_millis() as u64,
        truncated: false,
        message: None,
    })
}

async fn mysql_run_query(conn: &mut mysql_async::Conn, sql: &str) -> Result<QueryResult> {
    let t0 = Instant::now();
    let mut result = conn
        .query_iter(sql)
        .await
        .map_err(|error| anyhow!("Query MySQL gagal: {error}"))?;
    let columns: Vec<String> = result
        .columns_ref()
        .iter()
        .map(|c| c.name_str().into_owned())
        .collect();
    let column_types = result.columns_ref().iter().map(mysql_type_name).collect();
    if columns.is_empty() {
        let affected = result.affected_rows();
        let _ = result.drop_result().await;
        return Ok(QueryResult {
            columns: Vec::new(),
            column_types: Vec::new(),
            rows: Vec::new(),
            total_rows: Some(affected as i64),
            duration_ms: t0.elapsed().as_millis() as u64,
            truncated: false,
            message: Some(format!("{affected} baris terpengaruh.")),
        });
    }
    let raw_rows: Vec<mysql_async::Row> = result
        .collect()
        .await
        .context("Gagal mengambil hasil MySQL")?;
    let truncated = raw_rows.len() > MAX_QUERY_ROWS;
    let take_n = raw_rows.len().min(MAX_QUERY_ROWS);
    let mut rows = Vec::with_capacity(take_n);
    for r in raw_rows.into_iter().take(take_n) {
        rows.push(mysql_row_to_json(r));
    }
    let total_rows = Some(rows.len() as i64);
    Ok(QueryResult {
        columns,
        column_types,
        rows,
        total_rows,
        duration_ms: t0.elapsed().as_millis() as u64,
        truncated,
        message: if truncated {
            Some(format!("Menampilkan {MAX_QUERY_ROWS} baris pertama."))
        } else {
            None
        },
    })
}

fn mysql_key_filter(
    key: &HashMap<String, serde_json::Value>,
    params: &mut Vec<mysql_async::Value>,
) -> Result<String> {
    let mut parts = Vec::with_capacity(key.len());
    for (column, value) in key {
        parts.push(format!("{} = ?", quote_mysql_ident(column)?));
        params.push(json_to_mysql_val(value));
    }
    Ok(parts.join(" AND "))
}

async fn mysql_apply_edits(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
    edits: Vec<StagedEdit>,
    nested: bool,
) -> Result<usize> {
    let qname = if schema.is_empty() {
        quote_mysql_ident(table)?
    } else {
        format!("{}.{}", quote_mysql_ident(schema)?, quote_mysql_ident(table)?)
    };
    let mut statements = Vec::with_capacity(edits.len());
    for edit in edits {
        let mut params = Vec::new();
        let sql = match edit {
            StagedEdit::Insert { values } => {
                if values.is_empty() {
                    continue;
                }
                let mut cols = Vec::with_capacity(values.len());
                for (k, v) in &values {
                    cols.push(quote_mysql_ident(k)?);
                    params.push(json_to_mysql_val(v));
                }
                format!(
                    "INSERT INTO {qname} ({}) VALUES ({})",
                    cols.join(", "),
                    vec!["?"; cols.len()].join(", ")
                )
            }
            StagedEdit::Update { key, changes } => {
                if changes.is_empty() {
                    continue;
                }
                let mut sets = Vec::with_capacity(changes.len());
                for (k, v) in &changes {
                    sets.push(format!("{} = ?", quote_mysql_ident(k)?));
                    params.push(json_to_mysql_val(v));
                }
                let filter = mysql_key_filter(&key, &mut params)?;
                format!("UPDATE {qname} SET {} WHERE {filter}", sets.join(", "))
            }
            StagedEdit::Delete { key } => {
                let filter = mysql_key_filter(&key, &mut params)?;
                format!("DELETE FROM {qname} WHERE {filter}")
            }
        };
        statements.push((sql, params));
    }

    let (begin, commit, rollback) = edit_transaction(nested);
    conn.query_drop(begin)
        .await
        .context("Gagal memulai transaksi MySQL")?;
    let mut affected = 0usize;
    for (sql, params) in statements {
        if let Err(error) = conn.exec_drop(sql, params).await {
            let _ = conn.query_drop(rollback).await;
            return Err(anyhow!("Perubahan MySQL gagal: {error}"));
        }
        affected += conn.affected_rows() as usize;
    }
    conn.query_drop(commit)
        .await
        .context("Commit transaksi MySQL gagal")?;
    Ok(affected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutating_sql_ignores_comments_and_strings() {
        assert!(!is_mutating_sql("SELECT * FROM users WHERE name = 'DELETE'"));
        assert!(!is_mutating_sql("-- DROP TABLE users;\nSELECT /* UPDATE */ 1"));
        assert!(is_mutating_sql("DELETE FROM users WHERE id = 1"));
        assert!(is_mutating_sql(
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x"
        ));
        assert!(is_mutating_sql("SELECT 1; DROP TABLE users;"));
        // MySQL: `\'` does not end a string, so this hides nothing from the server.
        assert!(is_mutating_sql("SELECT '\\''; DELETE FROM users; SELECT ''"));
        // MySQL: `--1` is not a comment, so the DELETE after `;` still runs.
        assert!(is_mutating_sql("SELECT 1 --1; DELETE FROM users"));
        // PostgreSQL `COPY ... FROM PROGRAM` and friends.
        assert!(is_mutating_sql("COPY t FROM PROGRAM 'id'"));
        assert!(is_mutating_sql("SET default_transaction_read_only = off"));
        assert!(is_mutating_sql("CALL purge_old_rows()"));
        // Plain reads, including quoted identifiers named like keywords, stay allowed.
        assert!(!is_mutating_sql("SELECT `update`, \"delete\" FROM t WHERE a = 'x'"));
        assert!(!is_mutating_sql("select id, name from users order by id limit 10"));
    }

    #[test]
    fn quote_idents_escape_properly() {
        assert_eq!(quote_ident("users").unwrap(), "\"users\"");
        assert_eq!(quote_ident("a\"b").unwrap(), "\"a\"\"b\"");
        assert_eq!(quote_mysql_ident("users").unwrap(), "`users`");
        assert_eq!(quote_mysql_ident("a`b").unwrap(), "`a``b`");
        assert!(quote_ident("").is_err());
        assert!(quote_mysql_ident("").is_err());
    }

    #[tokio::test]
    async fn sqlite_session_roundtrips_schema_queries_and_edits() {
        let sessions = DbSessions::default();
        let snap = sessions
            .connect(&DbConnectRequest {
                session_id: "test-sqlite".into(),
                engine: DbEngine::Sqlite,
                host: String::new(),
                port: 0,
                database: ":memory:".into(),
                username: String::new(),
                password: String::new(),
                read_only: false,
                use_ssh: false,
                ssh_host: String::new(),
                ssh_port: 22,
                ssh_username: String::new(),
                ssh_password: String::new(),
                ssh_fingerprint: String::new(),
            })
            .await
            .unwrap();
        assert!(snap.tables.is_empty());

        sessions
            .run_query(
                "test-sqlite",
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
            )
            .await
            .unwrap();

        let applied = sessions
            .apply_edits(
                "test-sqlite",
                "main",
                "items",
                vec![StagedEdit::Insert {
                    values: HashMap::from([
                        ("id".into(), serde_json::json!(1)),
                        ("name".into(), serde_json::json!("alpha")),
                    ]),
                }],
            )
            .await
            .unwrap();
        assert_eq!(applied, 1);

        let snap = sessions.list_tables("test-sqlite").await.unwrap();
        assert_eq!(snap.tables.len(), 1);
        assert_eq!(snap.tables[0].name, "items");
        assert_eq!(snap.tables[0].rows, 1);

        let page = sessions
            .fetch_page("test-sqlite", "main", "items", 0, 50)
            .await
            .unwrap();
        assert_eq!(page.columns, vec!["id", "name"]);
        assert_eq!(
            page.rows,
            vec![vec![serde_json::json!(1), serde_json::json!("alpha")]]
        );

        let updated = sessions
            .apply_edits(
                "test-sqlite",
                "main",
                "items",
                vec![StagedEdit::Update {
                    key: HashMap::from([("id".into(), serde_json::json!(1))]),
                    changes: HashMap::from([("name".into(), serde_json::json!("beta"))]),
                }],
            )
            .await
            .unwrap();
        assert_eq!(updated, 1);

        let deleted = sessions
            .apply_edits(
                "test-sqlite",
                "main",
                "items",
                vec![StagedEdit::Delete {
                    key: HashMap::from([("id".into(), serde_json::json!(1))]),
                }],
            )
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        // Manual commit: grid edits and statements wait for the user.
        let count = |snap: DbSchemaSnapshot| snap.tables[0].rows;
        assert!(sessions.transaction("test-sqlite", TransactionAction::Manual).await.unwrap());
        let row = |id: i64| StagedEdit::Insert {
            values: HashMap::from([
                ("id".into(), serde_json::json!(id)),
                ("name".into(), serde_json::json!("x")),
            ]),
        };
        sessions.apply_edits("test-sqlite", "main", "items", vec![row(1)]).await.unwrap();
        sessions.transaction("test-sqlite", TransactionAction::Rollback).await.unwrap();
        assert_eq!(count(sessions.list_tables("test-sqlite").await.unwrap()), 0);
        sessions.run_query("test-sqlite", "INSERT INTO items VALUES (2, 'y')").await.unwrap();
        sessions.run_query("test-sqlite", "COMMIT").await.unwrap();
        sessions.run_query("test-sqlite", "INSERT INTO items VALUES (3, 'z')").await.unwrap();
        sessions.transaction("test-sqlite", TransactionAction::Rollback).await.unwrap();
        assert_eq!(count(sessions.list_tables("test-sqlite").await.unwrap()), 1);
        assert!(!sessions.transaction("test-sqlite", TransactionAction::Auto).await.unwrap());

        // Every key column counts, and an edit without one is refused.
        sessions
            .run_query("test-sqlite", "CREATE TABLE pair (a INT, b INT, v TEXT, PRIMARY KEY (a, b))")
            .await
            .unwrap();
        sessions
            .run_query("test-sqlite", "INSERT INTO pair VALUES (1, 1, 'p'), (1, 2, 'q')")
            .await
            .unwrap();
        let change = |key: &[(&str, i64)]| StagedEdit::Update {
            key: key.iter().map(|(k, v)| (k.to_string(), serde_json::json!(v))).collect(),
            changes: HashMap::from([("v".into(), serde_json::json!("baru"))]),
        };
        let edit = vec![change(&[("a", 1), ("b", 2)])];
        assert_eq!(sessions.apply_edits("test-sqlite", "main", "pair", edit).await.unwrap(), 1);
        assert!(sessions.apply_edits("test-sqlite", "main", "pair", vec![change(&[])]).await.is_err());

        // A running statement can be stopped.
        let sessions = Arc::new(sessions);
        let running = tokio::spawn({
            let sessions = Arc::clone(&sessions);
            async move {
                sessions
                    .run_query(
                        "test-sqlite",
                        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT COUNT(*) FROM n",
                    )
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        sessions.cancel("test-sqlite").await.unwrap();
        assert!(timeout(Duration::from_secs(5), running).await.unwrap().unwrap().is_err());

        sessions.disconnect("test-sqlite").await;
        assert!(sessions.cancel("test-sqlite").await.is_err());
    }

    #[test]
    fn show_statements_only_read() {
        assert!(!is_mutating_sql("SHOW CREATE TABLE `a`.`b`;"));
        assert!(is_mutating_sql("SHOW TABLES; DROP TABLE x"));
        assert!(is_mutating_sql("CREATE TABLE x (a int)"));
    }

    #[test]
    fn postgres_values_are_quoted() {
        assert_eq!(pg_literal(&serde_json::json!("O'Brien")), "'O''Brien'");
        assert_eq!(pg_literal(&serde_json::json!("a\\' b")), "E'a\\\\'' b'");
        assert_eq!(pg_literal(&serde_json::json!(5)), "'5'");
        assert_eq!(pg_literal(&serde_json::Value::Null), "NULL");
    }
}
