//! Native Database Client backend for SQLite and PostgreSQL (direct TCP or via SSH tunnel).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::types::ValueRef;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;

const MAX_QUERY_ROWS: usize = 2000;
const DB_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DbEngine {
    Sqlite,
    Postgres,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbConnectRequest {
    pub session_id: String,
    pub engine: DbEngine,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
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
    pub fn validate(&self) -> Result<()> {
        if self.session_id.trim().is_empty() {
            bail!("Session ID database tidak valid.");
        }
        if self.database.trim().is_empty() {
            match self.engine {
                DbEngine::Sqlite => bail!("Masukkan path file SQLite (atau :memory:)."),
                DbEngine::Postgres => bail!("Masukkan nama database PostgreSQL."),
            }
        }
        if self.engine == DbEngine::Postgres {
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
pub struct QueryResult {
    pub columns: Vec<String>,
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
        #[serde(rename = "pkCol")]
        pk_col: String,
        #[serde(rename = "pkVal")]
        pk_val: serde_json::Value,
        changes: HashMap<String, serde_json::Value>,
    },
    Delete {
        #[serde(rename = "pkCol")]
        pk_col: String,
        #[serde(rename = "pkVal")]
        pk_val: serde_json::Value,
    },
}

/// Quotes a SQL identifier safely (`"` escaped as `""`). Rejects empty or NUL-containing names.
pub fn quote_ident(name: &str) -> Result<String> {
    if name.is_empty() || name.contains('\0') {
        bail!("Identifier SQL tidak valid.");
    }
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}

/// Tokenizes SQL outside comments (`--`, `/* */`) and literals (`'...'`, `"..."`)
/// and returns true if any mutating keyword appears.
pub fn is_mutating_sql(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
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
        if b == b'\'' || b == b'"' {
            let quote = b;
            i += 1;
            while i < len {
                if bytes[i] == quote {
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
            ) {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

enum ActiveSession {
    Sqlite {
        conn: Arc<Mutex<rusqlite::Connection>>,
        read_only: bool,
    },
    Postgres {
        client: Arc<tokio_postgres::Client>,
        ssh_handle: Option<Arc<russh::client::Handle<crate::SshClientHandler>>>,
        read_only: bool,
    },
}

#[derive(Default)]
pub struct DbSessions {
    sessions: Arc<tokio::sync::Mutex<HashMap<String, ActiveSession>>>,
}

impl DbSessions {
    pub async fn connect(&self, req: &DbConnectRequest) -> Result<Vec<DbTable>> {
        req.validate()?;
        let session = match req.engine {
            DbEngine::Sqlite => {
                let db_path = req.database.clone();
                let read_only = req.read_only;
                let conn = tokio::task::spawn_blocking(move || open_sqlite(&db_path, read_only))
                    .await
                    .map_err(|e| anyhow!(e.to_string()))??;
                ActiveSession::Sqlite {
                    conn: Arc::new(Mutex::new(conn)),
                    read_only,
                }
            }
            DbEngine::Postgres => {
                let (client, ssh_handle) = connect_postgres(req).await?;
                ActiveSession::Postgres {
                    client: Arc::new(client),
                    ssh_handle,
                    read_only: req.read_only,
                }
            }
        };

        let tables = match &session {
            ActiveSession::Sqlite { conn, .. } => {
                let conn = conn.clone();
                tokio::task::spawn_blocking(move || sqlite_list_tables(&conn))
                    .await
                    .map_err(|e| anyhow!(e.to_string()))??
            }
            ActiveSession::Postgres { client, .. } => pg_list_tables(client).await?,
        };

        let old = self
            .sessions
            .lock()
            .await
            .insert(req.session_id.clone(), session);
        if let Some(ActiveSession::Postgres {
            ssh_handle: Some(handle),
            ..
        }) = old
        {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }
        Ok(tables)
    }

    pub async fn disconnect(&self, session_id: &str) {
        let removed = self.sessions.lock().await.remove(session_id);
        if let Some(ActiveSession::Postgres {
            ssh_handle: Some(handle),
            ..
        }) = removed
        {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }
    }

    pub async fn list_tables(&self, session_id: &str) -> Result<Vec<DbTable>> {
        let guard = self.sessions.lock().await;
        let session = guard
            .get(session_id)
            .ok_or_else(|| anyhow!("Database belum terhubung."))?;
        match session {
            ActiveSession::Sqlite { conn, .. } => {
                let conn = conn.clone();
                drop(guard);
                tokio::task::spawn_blocking(move || sqlite_list_tables(&conn))
                    .await
                    .map_err(|e| anyhow!(e.to_string()))?
            }
            ActiveSession::Postgres { client, .. } => {
                let client = client.clone();
                drop(guard);
                pg_list_tables(&client).await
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
        }
    }

    pub async fn run_query(&self, session_id: &str, sql: &str) -> Result<QueryResult> {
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
                pg_run_query(&client, &sql).await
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
                pg_apply_edits(&client, &schema, &table, edits).await
            }
        }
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

fn sqlite_val_to_json(val: ValueRef<'_>) -> serde_json::Value {
    match val {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => serde_json::json!(i),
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

fn sqlite_apply_edits(
    conn: &Mutex<rusqlite::Connection>,
    table: &str,
    edits: Vec<StagedEdit>,
) -> Result<usize> {
    let mut c = conn.lock().unwrap_or_else(|e| e.into_inner());
    let qtable = quote_ident(table)?;
    let tx = c.transaction().context("Gagal memulai transaksi SQLite")?;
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
            StagedEdit::Update {
                pk_col,
                pk_val,
                changes,
            } => {
                if changes.is_empty() {
                    continue;
                }
                let qpk = quote_ident(&pk_col)?;
                let mut sets = Vec::with_capacity(changes.len());
                let mut params: Vec<rusqlite::types::Value> = Vec::with_capacity(changes.len() + 1);
                for (idx, (k, v)) in changes.iter().enumerate() {
                    sets.push(format!("{} = ?{}", quote_ident(k)?, idx + 1));
                    params.push(json_to_sqlite_val(v));
                }
                params.push(json_to_sqlite_val(&pk_val));
                let sql = format!(
                    "UPDATE {qtable} SET {} WHERE {qpk} = ?{}",
                    sets.join(", "),
                    params.len()
                );
                let n = tx
                    .execute(&sql, rusqlite::params_from_iter(params))
                    .context("Update SQLite gagal")?;
                affected += n;
            }
            StagedEdit::Delete { pk_col, pk_val } => {
                let qpk = quote_ident(&pk_col)?;
                let sql = format!("DELETE FROM {qtable} WHERE {qpk} = ?1");
                let n = tx
                    .execute(&sql, [json_to_sqlite_val(&pk_val)])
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
    let mut pg = tokio_postgres::Config::new();
    pg.host(&req.host)
        .port(req.port)
        .user(&req.username)
        .dbname(&req.database);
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
        .with_context(|| format!("Tidak dapat menghubungi PostgreSQL di {}:{}", req.host, req.port))?;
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

fn pg_cell_to_json(row: &tokio_postgres::Row, idx: usize) -> serde_json::Value {
    use tokio_postgres::types::Type;
    let ty = row.columns()[idx].type_();
    match *ty {
        Type::BOOL => row
            .try_get::<_, Option<bool>>(idx)
            .ok()
            .flatten()
            .map(serde_json::Value::Bool)
            .unwrap_or(serde_json::Value::Null),
        Type::INT2 => row
            .try_get::<_, Option<i16>>(idx)
            .ok()
            .flatten()
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null),
        Type::INT4 => row
            .try_get::<_, Option<i32>>(idx)
            .ok()
            .flatten()
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null),
        Type::INT8 => row
            .try_get::<_, Option<i64>>(idx)
            .ok()
            .flatten()
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null),
        Type::FLOAT4 => row
            .try_get::<_, Option<f32>>(idx)
            .ok()
            .flatten()
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null),
        Type::FLOAT8 => row
            .try_get::<_, Option<f64>>(idx)
            .ok()
            .flatten()
            .map(|v| serde_json::json!(v))
            .unwrap_or(serde_json::Value::Null),
        _ => row
            .try_get::<_, Option<String>>(idx)
            .ok()
            .flatten()
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null),
    }
}

async fn pg_list_tables(client: &tokio_postgres::Client) -> Result<Vec<DbTable>> {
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

    let mut out = Vec::with_capacity(table_rows.len());
    for r in table_rows {
        let schema: String = r.get(0);
        let name: String = r.get(1);
        let kind: String = r.get(2);
        let rows: i64 = r.get(3);
        let columns = cols_by_table
            .remove(&(schema.clone(), name.clone()))
            .unwrap_or_default();
        out.push(DbTable {
            schema,
            name,
            kind,
            rows,
            columns,
        });
    }
    Ok(out)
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
    let rows_raw = client
        .query(
            &format!("SELECT * FROM {qname} LIMIT $1 OFFSET $2"),
            &[&limit, &offset],
        )
        .await
        .context("Gagal membaca data tabel PostgreSQL")?;

    let columns: Vec<String> = rows_raw
        .first()
        .map(|r| {
            r.columns()
                .iter()
                .map(|c| c.name().to_string())
                .collect()
        })
        .unwrap_or_default();
    let mut rows = Vec::with_capacity(rows_raw.len());
    for r in &rows_raw {
        let mut vals = Vec::with_capacity(columns.len());
        for idx in 0..columns.len() {
            vals.push(pg_cell_to_json(r, idx));
        }
        rows.push(vals);
    }
    Ok(QueryResult {
        columns,
        rows,
        total_rows: Some(total_rows),
        duration_ms: t0.elapsed().as_millis() as u64,
        truncated: false,
        message: None,
    })
}

async fn pg_run_query(client: &tokio_postgres::Client, sql: &str) -> Result<QueryResult> {
    let t0 = Instant::now();
    let rows_raw = client
        .query(sql, &[])
        .await
        .context("Query PostgreSQL gagal")?;
    if rows_raw.is_empty() {
        return Ok(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
            total_rows: Some(0),
            duration_ms: t0.elapsed().as_millis() as u64,
            truncated: false,
            message: Some("Query berhasil dijalankan (0 baris).".into()),
        });
    }
    let columns: Vec<String> = rows_raw[0]
        .columns()
        .iter()
        .map(|c| c.name().to_string())
        .collect();
    let truncated = rows_raw.len() > MAX_QUERY_ROWS;
    let take_n = rows_raw.len().min(MAX_QUERY_ROWS);
    let mut rows = Vec::with_capacity(take_n);
    for r in &rows_raw[..take_n] {
        let mut vals = Vec::with_capacity(columns.len());
        for idx in 0..columns.len() {
            vals.push(pg_cell_to_json(r, idx));
        }
        rows.push(vals);
    }
    Ok(QueryResult {
        columns,
        rows,
        total_rows: Some(rows_raw.len() as i64),
        duration_ms: t0.elapsed().as_millis() as u64,
        truncated,
        message: if truncated {
            Some(format!("Menampilkan {MAX_QUERY_ROWS} baris pertama."))
        } else {
            None
        },
    })
}

fn pg_text_literal(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

async fn pg_apply_edits(
    client: &tokio_postgres::Client,
    schema: &str,
    table: &str,
    edits: Vec<StagedEdit>,
) -> Result<usize> {
    let qname = format!("{}.{}", quote_ident(schema)?, quote_ident(table)?);
    let mut client_mut = client;
    let _ = &mut client_mut;
    client
        .batch_execute("BEGIN")
        .await
        .context("Gagal memulai transaksi PostgreSQL")?;
    let mut affected = 0usize;

    for edit in edits {
        let res: Result<u64> = async {
            match edit {
                StagedEdit::Insert { values } => {
                    if values.is_empty() {
                        return Ok(0);
                    }
                    let mut cols = Vec::with_capacity(values.len());
                    let mut placeholders = Vec::with_capacity(values.len());
                    let mut owned: Vec<Option<String>> = Vec::with_capacity(values.len());
                    for (idx, (k, v)) in values.iter().enumerate() {
                        cols.push(quote_ident(k)?);
                        placeholders.push(format!("${}", idx + 1));
                        owned.push(pg_text_literal(v));
                    }
                    let sql = format!(
                        "INSERT INTO {qname} ({}) VALUES ({})",
                        cols.join(", "),
                        placeholders.join(", ")
                    );
                    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = owned
                        .iter()
                        .map(|o| o as &(dyn tokio_postgres::types::ToSql + Sync))
                        .collect();
                    client.execute(&sql, &refs).await.context("Insert PostgreSQL gagal")
                }
                StagedEdit::Update {
                    pk_col,
                    pk_val,
                    changes,
                } => {
                    if changes.is_empty() {
                        return Ok(0);
                    }
                    let qpk = quote_ident(&pk_col)?;
                    let mut sets = Vec::with_capacity(changes.len());
                    let mut owned: Vec<Option<String>> = Vec::with_capacity(changes.len() + 1);
                    for (idx, (k, v)) in changes.iter().enumerate() {
                        sets.push(format!("{} = ${}", quote_ident(k)?, idx + 1));
                        owned.push(pg_text_literal(v));
                    }
                    owned.push(pg_text_literal(&pk_val));
                    let sql = format!(
                        "UPDATE {qname} SET {} WHERE {qpk}::text = ${}",
                        sets.join(", "),
                        owned.len()
                    );
                    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = owned
                        .iter()
                        .map(|o| o as &(dyn tokio_postgres::types::ToSql + Sync))
                        .collect();
                    client.execute(&sql, &refs).await.context("Update PostgreSQL gagal")
                }
                StagedEdit::Delete { pk_col, pk_val } => {
                    let qpk = quote_ident(&pk_col)?;
                    let pk = pg_text_literal(&pk_val);
                    let sql = format!("DELETE FROM {qname} WHERE {qpk}::text = $1");
                    client
                        .execute(&sql, &[&pk])
                        .await
                        .context("Delete PostgreSQL gagal")
                }
            }
        }
        .await;

        match res {
            Ok(n) => affected += n as usize,
            Err(err) => {
                let _ = client.batch_execute("ROLLBACK").await;
                return Err(err);
            }
        }
    }

    client
        .batch_execute("COMMIT")
        .await
        .context("Commit transaksi PostgreSQL gagal")?;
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
        assert!(is_mutating_sql("WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x"));
        assert!(is_mutating_sql("SELECT 1; DROP TABLE users;"));
    }

    #[test]
    fn quote_ident_escapes_double_quotes_and_rejects_empty() {
        assert_eq!(quote_ident("users").unwrap(), "\"users\"");
        assert_eq!(quote_ident("a\"b").unwrap(), "\"a\"\"b\"");
        assert!(quote_ident("").is_err());
        assert!(quote_ident("bad\0name").is_err());
    }

    #[tokio::test]
    async fn sqlite_session_roundtrips_schema_queries_and_edits() {
        let sessions = DbSessions::default();
        let tables = sessions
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
        assert!(tables.is_empty());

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

        let tables = sessions.list_tables("test-sqlite").await.unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "items");
        assert_eq!(tables[0].rows, 1);

        let page = sessions
            .fetch_page("test-sqlite", "main", "items", 0, 50)
            .await
            .unwrap();
        assert_eq!(page.columns, vec!["id", "name"]);
        assert_eq!(page.rows, vec![vec![serde_json::json!(1), serde_json::json!("alpha")]]);

        let updated = sessions
            .apply_edits(
                "test-sqlite",
                "main",
                "items",
                vec![StagedEdit::Update {
                    pk_col: "id".into(),
                    pk_val: serde_json::json!(1),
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
                    pk_col: "id".into(),
                    pk_val: serde_json::json!(1),
                }],
            )
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        sessions.disconnect("test-sqlite").await;
    }
}
