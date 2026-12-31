// The statements behind the database session's tree, inspector, administration pages and export,
// for each engine. They only read, so they also work on a read-only profile.

export function quoteName(engine, name) {
  const mark = engine === 'mysql' ? '`' : '"';
  return mark + String(name ?? '').replaceAll(mark, mark + mark) + mark;
}

export function quoteText(engine, text) {
  const quoted = String(text).replaceAll("'", "''");
  if (engine === 'mysql') return `'${quoted.replaceAll('\\', '\\\\')}'`;
  return `'${quoted}'`;
}

export function fullName(engine, { schema, name }) {
  return schema && engine !== 'sqlite' ? `${quoteName(engine, schema)}.${quoteName(engine, name)}` : quoteName(engine, name);
}

/** A value from a result as it would be written in a statement. */
export function sqlLiteral(engine, value) {
  if (value === null || value === undefined) return 'NULL';
  if (typeof value === 'number') return String(value);
  if (typeof value === 'boolean') return engine === 'postgres' ? String(value) : value ? '1' : '0';
  return quoteText(engine, typeof value === 'object' ? JSON.stringify(value) : value);
}

/** Ready-made statements for a table, as in Workbench's "Send to SQL Editor". */
export function tableStatement(engine, table, kind) {
  const name = fullName(engine, table);
  const columns = table.columns.map(c => quoteName(engine, c.name));
  const keys = table.columns.filter(c => c.pk).map(c => quoteName(engine, c.name));
  const where = `WHERE ${(keys.length ? keys : columns.slice(0, 1)).map(c => `${c} = ?`).join(' AND ')}`;
  switch (kind) {
    case 'select':
      return `SELECT ${columns.join(',\n    ')}\nFROM ${name};`;
    case 'insert':
      return `INSERT INTO ${name}\n(${columns.join(',\n')})\nVALUES\n(${columns.map(() => '?').join(', ')});`;
    case 'update':
      return `UPDATE ${name}\nSET\n${columns.map(c => `${c} = ?`).join(',\n')}\n${where};`;
    default:
      return `DELETE FROM ${name}\n${where};`;
  }
}

const text = quoteText;

/** The parts of a table shown in the tree and the inspector. Each is one query. */
export function tableDetails(engine, table) {
  const name = fullName(engine, table);
  const schemaText = text(engine, table.schema);
  const tableText = text(engine, table.name);
  if (engine === 'mysql') {
    return {
      info: `SHOW TABLE STATUS FROM ${quoteName(engine, table.schema)} WHERE Name = ${tableText}`,
      columns: `SHOW FULL COLUMNS FROM ${name}`,
      indexes: `SELECT INDEX_NAME AS \`Name\`, GROUP_CONCAT(COLUMN_NAME ORDER BY SEQ_IN_INDEX) AS \`Columns\`, IF(MAX(NON_UNIQUE) = 0, 'YES', 'NO') AS \`Unique\`, MAX(INDEX_TYPE) AS \`Type\`, MAX(CARDINALITY) AS \`Cardinality\` FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ${schemaText} AND TABLE_NAME = ${tableText} GROUP BY INDEX_NAME`,
      foreignKeys: `SELECT k.CONSTRAINT_NAME AS \`Name\`, GROUP_CONCAT(k.COLUMN_NAME ORDER BY k.ORDINAL_POSITION) AS \`Columns\`, CONCAT(MAX(k.REFERENCED_TABLE_SCHEMA), '.', MAX(k.REFERENCED_TABLE_NAME)) AS \`Referenced table\`, GROUP_CONCAT(k.REFERENCED_COLUMN_NAME ORDER BY k.ORDINAL_POSITION) AS \`Referenced columns\`, MAX(r.UPDATE_RULE) AS \`On update\`, MAX(r.DELETE_RULE) AS \`On delete\` FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.REFERENTIAL_CONSTRAINTS r ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME WHERE k.TABLE_SCHEMA = ${schemaText} AND k.TABLE_NAME = ${tableText} AND k.REFERENCED_TABLE_NAME IS NOT NULL GROUP BY k.CONSTRAINT_NAME`,
      triggers: `SELECT TRIGGER_NAME AS \`Name\`, ACTION_TIMING AS \`Timing\`, EVENT_MANIPULATION AS \`Event\`, ACTION_STATEMENT AS \`Statement\` FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = ${schemaText} AND EVENT_OBJECT_TABLE = ${tableText}`,
    };
  }
  if (engine === 'postgres') {
    const relation = `${text(engine, name)}::regclass`;
    return {
      info: `SELECT c.relname AS "Name", pg_get_userbyid(c.relowner) AS "Owner", c.reltuples::bigint AS "Rows (estimate)", pg_size_pretty(pg_relation_size(c.oid)) AS "Data size", pg_size_pretty(pg_indexes_size(c.oid)) AS "Index size", pg_size_pretty(pg_total_relation_size(c.oid)) AS "Total size", obj_description(c.oid) AS "Description" FROM pg_class c WHERE c.oid = ${relation}`,
      columns: `SELECT a.attname AS "Name", format_type(a.atttypid, a.atttypmod) AS "Type", CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END AS "Nullable", pg_get_expr(d.adbin, d.adrelid) AS "Default", col_description(a.attrelid, a.attnum) AS "Description" FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum WHERE a.attrelid = ${relation} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum`,
      indexes: `SELECT indexname AS "Name", indexdef AS "Definition" FROM pg_indexes WHERE schemaname = ${schemaText} AND tablename = ${tableText} ORDER BY 1`,
      foreignKeys: `SELECT conname AS "Name", pg_get_constraintdef(oid) AS "Definition" FROM pg_constraint WHERE conrelid = ${relation} AND contype = 'f' ORDER BY 1`,
      triggers: `SELECT tgname AS "Name", pg_get_triggerdef(oid) AS "Definition" FROM pg_trigger WHERE tgrelid = ${relation} AND NOT tgisinternal ORDER BY 1`,
    };
  }
  return {
    info: `SELECT name AS "Name", type AS "Type", (SELECT COUNT(*) FROM ${name}) AS "Rows" FROM sqlite_master WHERE name = ${tableText}`,
    columns: `SELECT name AS "Name", type AS "Type", CASE "notnull" WHEN 0 THEN 'YES' ELSE 'NO' END AS "Nullable", dflt_value AS "Default", pk AS "Key" FROM pragma_table_xinfo(${tableText})`,
    indexes: `SELECT l.name AS "Name", (SELECT group_concat(name) FROM pragma_index_info(l.name)) AS "Columns", CASE l."unique" WHEN 0 THEN 'NO' ELSE 'YES' END AS "Unique" FROM pragma_index_list(${tableText}) l`,
    foreignKeys: `SELECT 'fk_' || id AS "Name", group_concat("from") AS "Columns", "table" AS "Referenced table", group_concat("to") AS "Referenced columns", on_update AS "On update", on_delete AS "On delete" FROM pragma_foreign_key_list(${tableText}) GROUP BY id`,
    triggers: `SELECT name AS "Name", sql AS "Definition" FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ${tableText}`,
  };
}

/** Stored procedures and functions: columns name, kind, reference. */
export function routinesQuery(engine, schema) {
  if (engine === 'mysql') {
    return `SELECT ROUTINE_NAME, LOWER(ROUTINE_TYPE), ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ${text(engine, schema)} ORDER BY 1`;
  }
  if (engine === 'postgres') {
    return `SELECT p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')', CASE WHEN p.prokind = 'p' THEN 'procedure' ELSE 'function' END, p.oid::text FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = ${text(engine, schema)} AND p.prokind IN ('f', 'p') ORDER BY 1`;
  }
  return '';
}

const lastCell = data => data.rows?.[0]?.at(-1) ?? null;

/** The statement that creates an object, as the server knows it. */
export async function createStatement(engine, run, { schema, name, kind, ref }) {
  const target = fullName(engine, { schema, name });
  if (engine === 'mysql') {
    const data = await run(`SHOW CREATE ${kind.toUpperCase()} ${target}`);
    const at = data.columns.findIndex(c => /^(Create |SQL Original)/i.test(c));
    const sql = data.rows[0]?.[at];
    if (!sql) throw new Error(`Definisi ${name} tidak dapat dibaca. Akun ini mungkin tidak punya izin.`);
    return sql;
  }
  if (engine === 'sqlite') {
    const sql = lastCell(await run(`SELECT sql FROM sqlite_master WHERE name = ${text(engine, name)}`));
    if (!sql) throw new Error(`Definisi ${name} tidak ditemukan.`);
    return sql;
  }
  if (kind === 'procedure' || kind === 'function') {
    return String(lastCell(await run(`SELECT pg_get_functiondef(${Number(ref)})`))).trimEnd();
  }
  const relation = `${text(engine, target)}::regclass`;
  if (kind === 'view') {
    const [relkind, body] = (await run(`SELECT relkind, pg_get_viewdef(oid, true) FROM pg_class WHERE oid = ${relation}`)).rows[0];
    return `CREATE ${relkind === 'm' ? 'MATERIALIZED ' : ''}VIEW ${target} AS\n${body.replace(/;\s*$/, '')}`;
  }
  const parts = await postgresTable(run, target, relation);
  return [parts.create, ...parts.foreignKeys, ...parts.indexes].join(';\n\n');
}

async function postgresTable(run, target, relation) {
  const columns = await run(`SELECT quote_ident(a.attname), format_type(a.atttypid, a.atttypmod), a.attnotnull::text, pg_get_expr(d.adbin, d.adrelid), COALESCE(to_jsonb(a)->>'attidentity', ''), COALESCE(to_jsonb(a)->>'attgenerated', '') FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum WHERE a.attrelid = ${relation} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum`);
  const constraints = await run(`SELECT quote_ident(conname), contype::text, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = ${relation} AND contype IN ('p', 'u', 'c', 'x', 'f') ORDER BY contype = 'f', conname`);
  const indexes = await run(`SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i WHERE i.indrelid = ${relation} AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid AND c.contype IN ('p', 'u', 'x')) ORDER BY 1`);
  const serial = { smallint: 'smallserial', integer: 'serial', bigint: 'bigserial' };
  const lines = columns.rows.map(([name, type, notNull, preset, identity, generated]) => {
    const isSerial = serial[type] && /^nextval\(/.test(preset ?? '');
    let line = `    ${name} ${isSerial ? serial[type] : type}`;
    if (generated) line += ` GENERATED ALWAYS AS (${preset}) STORED`;
    else if (identity) line += ` GENERATED ${identity === 'a' ? 'ALWAYS' : 'BY DEFAULT'} AS IDENTITY`;
    else if (preset && !isSerial) line += ` DEFAULT ${preset}`;
    return notNull === 'true' ? `${line} NOT NULL` : line;
  });
  const foreignKeys = [];
  for (const [name, type, definition] of constraints.rows) {
    if (type === 'f') foreignKeys.push(`ALTER TABLE ${target} ADD CONSTRAINT ${name} ${definition}`);
    else lines.push(`    CONSTRAINT ${name} ${definition}`);
  }
  return {
    create: `CREATE TABLE ${target} (\n${lines.join(',\n')}\n)`,
    foreignKeys,
    indexes: indexes.rows.map(([definition]) => definition),
    numbered: columns.rows.filter(([, type, , preset, identity]) => identity || (serial[type] && /^nextval\(/.test(preset ?? ''))).map(([name]) => name),
  };
}

/** Pages of the Administration tab: {id, title, query | queries}. */
export function adminPages(engine) {
  if (engine === 'mysql') {
    const value = (label, expression) => `SELECT '${label}' AS \`Name\`, CAST(${expression} AS CHAR) AS \`Value\``;
    return [
      {
        id: 'status', title: 'Server Status', live: true,
        queries: [
          [value('Version', '@@version'), value('Distribution', '@@version_comment'), value('Host', '@@hostname'), value('Port', '@@port'),
            value('Data directory', '@@datadir'), value('Character set', '@@character_set_server'), value('Max connections', '@@max_connections'),
            value('Signed in as', 'CURRENT_USER()')].join(' UNION ALL '),
          "SHOW GLOBAL STATUS WHERE Variable_name IN ('Uptime', 'Threads_connected', 'Threads_running', 'Max_used_connections', 'Questions', 'Slow_queries', 'Open_tables', 'Bytes_received', 'Bytes_sent', 'Aborted_connects', 'Innodb_buffer_pool_pages_total', 'Innodb_buffer_pool_pages_free')",
        ],
      },
      { id: 'connections', title: 'Client Connections', live: true, queries: ['SHOW FULL PROCESSLIST'], kill: id => `KILL ${Number(id)}` },
      { id: 'users', title: 'Users and Privileges', queries: ['SELECT User, Host, plugin AS Plugin, account_locked AS Locked, password_expired AS `Password expired` FROM mysql.user ORDER BY User, Host'], grants: row => `SHOW GRANTS FOR ${text(engine, row[0])}@${text(engine, row[1])}` },
      { id: 'status-variables', title: 'Status Variables', queries: ['SHOW GLOBAL STATUS'] },
      { id: 'system-variables', title: 'System Variables', queries: ['SHOW GLOBAL VARIABLES'] },
    ];
  }
  if (engine === 'postgres') {
    return [
      {
        id: 'status', title: 'Server Status', live: true,
        queries: ["SELECT x.name AS \"Name\", x.value AS \"Value\" FROM (SELECT version(), current_database(), current_user::text, pg_postmaster_start_time()::text AS started, pg_size_pretty(pg_database_size(current_database())) AS size, (SELECT count(*) FROM pg_stat_activity)::text AS connections, current_setting('max_connections') AS max_connections, s.xact_commit::text AS commits, s.xact_rollback::text AS rollbacks, s.blks_hit::text AS cache_hits, s.blks_read::text AS disk_reads, s.deadlocks::text FROM pg_stat_database s WHERE s.datname = current_database()) d, LATERAL jsonb_each_text(to_jsonb(d)) AS x(name, value)"],
      },
      { id: 'connections', title: 'Client Connections', live: true, queries: ['SELECT pid AS "Id", usename AS "User", client_addr::text AS "Host", datname AS "Database", state AS "State", (now() - query_start)::text AS "Time", query AS "Info" FROM pg_stat_activity ORDER BY pid'], kill: id => `SELECT pg_terminate_backend(${Number(id)})` },
      { id: 'users', title: 'Users and Privileges', queries: ['SELECT rolname AS "Role", rolsuper AS "Superuser", rolcreatedb AS "Create databases", rolcreaterole AS "Create roles", rolcanlogin AS "Can sign in", rolreplication AS "Replication", rolconnlimit AS "Connection limit" FROM pg_roles ORDER BY 1'] },
      { id: 'system-variables', title: 'System Variables', queries: ['SELECT name AS "Name", current_setting(name) AS "Value", short_desc AS "Description" FROM pg_settings ORDER BY 1'] },
    ];
  }
  const pragma = (label, name) => `SELECT '${label}', CAST(${name} AS TEXT) FROM pragma_${name}`;
  return [
    {
      id: 'status', title: 'Server Status',
      queries: [[`SELECT 'SQLite version' AS "Name", sqlite_version() AS "Value"`, "SELECT 'Database size (bytes)', CAST(page_count * page_size AS TEXT) FROM pragma_page_count, pragma_page_size",
        pragma('Page size', 'page_size'), pragma('Free pages', 'freelist_count'), pragma('Journal mode', 'journal_mode'), pragma('Encoding', 'encoding'),
        pragma('Foreign keys enforced', 'foreign_keys'), pragma('Integrity', 'quick_check')].join(' UNION ALL ')],
    },
    { id: 'system-variables', title: 'Compile Options', queries: ['SELECT compile_options AS "Name" FROM pragma_compile_options'] },
  ];
}

/** The row query of "Search Table Data". */
export function searchQuery(engine, table, term, limit) {
  const pattern = text(engine, `%${term.replace(/[|%_]/g, '|$&')}%`);
  const conditions = table.columns.map(({ name }) => {
    const column = quoteName(engine, name);
    if (engine === 'postgres') return `${column}::text ILIKE ${pattern} ESCAPE '|'`;
    return `CAST(${column} AS ${engine === 'mysql' ? 'CHAR' : 'TEXT'}) LIKE ${pattern} ESCAPE '|'`;
  });
  return `SELECT * FROM ${fullName(engine, table)} WHERE ${conditions.join(' OR ')} LIMIT ${limit}`;
}

// Written by the database itself, so that every type survives: a result only carries text.
function literalExpression(engine, column) {
  const name = quoteName(engine, column.name);
  if (engine === 'sqlite') return `quote(${name})`;
  if (engine === 'postgres') return `quote_nullable(${name}::text)`;
  if (/^bit/i.test(column.dataType)) return `IF(${name} IS NULL, 'NULL', CONCAT('b''', BIN(${name} + 0), ''''))`;
  if (/blob|binary|geometry|point|linestring|polygon|collection/i.test(column.dataType)) return `IF(${name} IS NULL, 'NULL', CONCAT('x''', HEX(${name}), ''''))`;
  return `QUOTE(${name})`;
}

const EXPORT_PAGE = 1000;
const EXPORT_CHARS = 500_000;

/**
 * Writes tables as a script that builds them again. `options` is {tables, structure, data, drop,
 * routines: [{schema, name, kind, ref}]}; `progress(text)` is told what is being read and may
 * throw to stop. Returns the script in pieces.
 */
export async function exportSql(engine, run, options, progress = () => {}) {
  const { tables, structure, data, drop, routines = [] } = options;
  const out = [`-- ShellCrab SQL export (${engine})\n\n`];
  const base = tables.filter(t => t.kind !== 'view');
  const views = tables.filter(t => t.kind === 'view');
  const after = [];
  if (engine === 'mysql') {
    const offset = lastCell(await run("SELECT DATE_FORMAT(ADDTIME('2000-01-02 00:00:00', TIMEDIFF(NOW(), UTC_TIMESTAMP())), '%j %H:%i')"));
    const [day, hour, minute] = String(offset).split(/[ :]/).map(Number);
    const minutes = (day - 2) * 1440 + hour * 60 + minute;
    const pad = n => String(n).padStart(2, '0');
    const zone = `${minutes < 0 ? '-' : '+'}${pad(Math.floor(Math.abs(minutes) / 60))}:${pad(Math.abs(minutes) % 60)}`;
    out.push(`SET NAMES utf8mb4;\nSET @OLD_FOREIGN_KEY_CHECKS = @@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS = 0;\nSET @OLD_SQL_MODE = @@SQL_MODE, SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';\nSET @OLD_TIME_ZONE = @@TIME_ZONE, TIME_ZONE = '${zone}';\n\n`);
  } else if (engine === 'sqlite') {
    out.push('PRAGMA foreign_keys = OFF;\n\n');
  }
  for (const table of base) {
    const name = fullName(engine, table);
    progress(table.name);
    let parts = null;
    if (engine === 'postgres') parts = await postgresTable(run, name, `${text(engine, name)}::regclass`);
    if (structure) {
      if (drop) out.push(`DROP TABLE IF EXISTS ${name}${engine === 'postgres' ? ' CASCADE' : ''};\n`);
      out.push(`${parts ? parts.create : await createStatement(engine, run, { ...table, kind: 'table' })};\n\n`);
      if (parts) after.push(...parts.indexes, ...parts.foreignKeys);
      const details = tableDetails(engine, table);
      if (engine === 'sqlite') {
        const more = await run(`SELECT sql FROM sqlite_master WHERE type IN ('index', 'trigger') AND tbl_name = ${text(engine, table.name)} AND sql IS NOT NULL ORDER BY type`);
        after.push(...more.rows.map(([sql]) => sql));
      } else if (engine === 'postgres') {
        after.push(...(await run(details.triggers)).rows.map(([, definition]) => definition));
      } else {
        for (const [trigger] of (await run(details.triggers)).rows) {
          after.push(await createStatement(engine, run, { schema: table.schema, name: trigger, kind: 'trigger' }));
        }
      }
    }
    if (!data) continue;
    let columns = table.columns;
    if (engine === 'mysql') {
      const computed = await run(`SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ${text(engine, table.schema)} AND TABLE_NAME = ${text(engine, table.name)} AND GENERATION_EXPRESSION <> ''`);
      columns = columns.filter(c => !computed.rows.some(([generated]) => generated === c.name));
    } else if (engine === 'postgres') {
      const computed = await run(`SELECT column_name FROM information_schema.columns WHERE table_schema = ${text(engine, table.schema)} AND table_name = ${text(engine, table.name)} AND is_generated = 'ALWAYS'`);
      columns = columns.filter(c => !computed.rows.some(([generated]) => generated === c.name));
    }
    if (!columns.length) continue;
    const keys = columns.filter(c => c.pk).map(c => quoteName(engine, c.name));
    const fallback = { postgres: 'ctid', sqlite: 'rowid', mysql: '' }[engine];
    const order = keys.length ? keys.join(', ') : fallback;
    const names = columns.map(c => quoteName(engine, c.name)).join(', ');
    const head = `INSERT INTO ${name} (${names})${engine === 'postgres' ? ' OVERRIDING SYSTEM VALUE' : ''} VALUES\n`;
    for (let offset = 0; ; offset += EXPORT_PAGE) {
      progress(offset ? `${table.name} (${offset} baris)` : table.name);
      const page = await run(`SELECT ${columns.map(c => literalExpression(engine, c)).join(', ')} FROM ${name}${order ? ` ORDER BY ${order}` : ''} LIMIT ${EXPORT_PAGE} OFFSET ${offset}`);
      let rows = [];
      let size = 0;
      const flush = () => {
        if (rows.length) out.push(`${head}${rows.join(',\n')};\n`);
        rows = [];
        size = 0;
      };
      for (const row of page.rows) {
        const line = `(${row.join(', ')})`;
        if (size + line.length > EXPORT_CHARS || rows.length >= 100) flush();
        rows.push(line);
        size += line.length;
      }
      flush();
      if (page.rows.length < EXPORT_PAGE) break;
    }
    for (const column of parts?.numbered ?? []) {
      out.push(`SELECT setval(pg_get_serial_sequence(${text(engine, name)}, ${text(engine, column.replace(/^"(.*)"$/, '$1').replaceAll('""', '"'))}), COALESCE(MAX(${column}), 1), MAX(${column}) IS NOT NULL) FROM ${name};\n`);
    }
    out.push('\n');
  }
  if (engine === 'mysql') out.push('SET SQL_MODE = @OLD_SQL_MODE;\n\n');
  const add = (sql) => {
    out.push(engine === 'mysql' ? `DELIMITER $$\n${sql}$$\nDELIMITER ;\n\n` : `${sql};\n\n`);
  };
  if (structure) {
    for (const routine of routines) {
      progress(routine.name);
      if (drop && engine === 'mysql') out.push(`DROP ${routine.kind.toUpperCase()} IF EXISTS ${fullName(engine, routine)};\n`);
      add(await createStatement(engine, run, routine));
    }
    for (const sql of after) add(sql);
    for (const view of views) {
      progress(view.name);
      const sql = await createStatement(engine, run, view);
      if (drop && !/^CREATE MATERIALIZED/.test(sql)) out.push(`DROP VIEW IF EXISTS ${fullName(engine, view)};\n`);
      out.push(`${sql};\n\n`);
    }
  }
  if (engine === 'mysql') out.push('SET TIME_ZONE = @OLD_TIME_ZONE;\nSET FOREIGN_KEY_CHECKS = @OLD_FOREIGN_KEY_CHECKS;\n');
  else if (engine === 'sqlite') out.push('PRAGMA foreign_keys = ON;\n');
  return out;
}

/** Rows of a result as CSV, JSON or INSERT statements. */
export function resultText(engine, format, { columns, rows, name }) {
  if (format === 'json') {
    return JSON.stringify(rows.map(row => Object.fromEntries(columns.map((column, i) => [column, row[i]]))), null, 2);
  }
  if (format === 'sql') {
    const target = name ? fullName(engine, name) : quoteName(engine, 'table');
    const head = `INSERT INTO ${target} (${columns.map(c => quoteName(engine, c)).join(', ')}) VALUES`;
    return rows.map(row => `${head} (${row.map(value => sqlLiteral(engine, value)).join(', ')});`).join('\n');
  }
  const cell = (value) => {
    const shown = value === null || value === undefined ? '' : typeof value === 'object' ? JSON.stringify(value) : String(value);
    return /[",\r\n]/.test(shown) ? `"${shown.replaceAll('"', '""')}"` : shown;
  };
  return [columns, ...rows].map(row => row.map(cell).join(',')).join('\n');
}
