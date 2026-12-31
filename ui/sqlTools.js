// SQL text helpers for the database session: colouring, splitting a script into statements,
// formatting. They only need to recognise words, strings and comments, not to understand SQL.

const KEYWORDS = new Set(`ADD AFTER ALL ALTER ANALYZE AND AS ASC AUTO_INCREMENT AUTOINCREMENT BEFORE BEGIN BETWEEN BY CALL
CASCADE CASE CHECK COLUMN COMMIT CONSTRAINT CREATE CROSS DATABASE DEFAULT DEFINER DELETE DELIMITER DESC DESCRIBE DISTINCT
DO DROP EACH ELSE ELSEIF END ENGINE EXCEPT EXISTS EXPLAIN FALSE FETCH FOR FOREIGN FROM FULL FUNCTION GRANT GROUP HAVING
IF ILIKE IN INDEX INNER INSERT INTERSECT INTERVAL INTO IS JOIN KEY LEFT LIKE LIMIT LOOP MATERIALIZED NATURAL NOT NULL
OFFSET ON OR ORDER OUTER OVER PARTITION PRAGMA PRIMARY PROCEDURE RECURSIVE REFERENCES RENAME REPLACE RETURN RETURNING
RETURNS REVOKE RIGHT ROLLBACK ROW ROWS SAVEPOINT SCHEMA SELECT SET SHOW START TABLE TEMPORARY THEN TO TRANSACTION TRIGGER
TRUE TRUNCATE UNION UNIQUE UPDATE USE USING VACUUM VALUES VIEW WHEN WHERE WHILE WINDOW WITH`.split(/\s+/));

const TYPES = new Set(`BIGINT BINARY BIT BLOB BOOL BOOLEAN BYTEA CHAR DATE DATETIME DECIMAL DOUBLE ENUM FLOAT INT INTEGER
JSON JSONB LONGBLOB LONGTEXT MEDIUMINT MEDIUMTEXT NUMERIC REAL SERIAL SMALLINT TEXT TIME TIMESTAMP TIMESTAMPTZ TINYINT
UNSIGNED UUID VARBINARY VARCHAR YEAR`.split(/\s+/));

export const SQL_WORDS = [...KEYWORDS, ...TYPES].sort();

const WORD = /[\p{L}_][\p{L}\p{N}_$]*/uy;
const NUMBER = /\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/y;
const DOLLAR_TAG = /\$(?:[A-Za-z_]\w*)?\$/y;

function matchAt(pattern, text, at) {
  pattern.lastIndex = at;
  return pattern.exec(text)?.[0] ?? '';
}

function quotedEnd(text, at, engine) {
  const quote = text[at];
  const escapes = quote !== '`' && (engine === 'mysql'
    || (engine === 'postgres' && quote === "'" && /(^|[^\p{L}\p{N}_])[eE]$/u.test(text.slice(Math.max(0, at - 2), at))));
  let i = at + 1;
  while (i < text.length) {
    if (escapes && text[i] === '\\') i += 2;
    else if (text[i] !== quote) i += 1;
    else if (text[i + 1] === quote) i += 2;
    else return i + 1;
  }
  return text.length;
}

/** Splits SQL into tokens {type, start, end}; together they cover the whole text. */
export function tokenizeSql(text, engine = 'mysql', from = 0) {
  const tokens = [];
  let i = from;
  while (i < text.length) {
    const start = i;
    const ch = text[i];
    let type = 'symbol';
    const dashes = text.startsWith('--', i) && (engine !== 'mysql' || i + 2 >= text.length || /\s/.test(text[i + 2]));
    if (/\s/.test(ch)) {
      while (i < text.length && /\s/.test(text[i])) i += 1;
      type = 'space';
    } else if (dashes || (ch === '#' && engine === 'mysql')) {
      const newline = text.indexOf('\n', i);
      i = newline < 0 ? text.length : newline;
      type = 'comment';
    } else if (text.startsWith('/*', i)) {
      const close = text.indexOf('*/', i + 2);
      i = close < 0 ? text.length : close + 2;
      type = 'comment';
    } else if (ch === "'" || ch === '"' || ch === '`') {
      i = quotedEnd(text, i, engine);
      type = ch === "'" || (ch === '"' && engine === 'mysql') ? 'string' : 'name';
    } else if (ch === '$' && engine === 'postgres' && matchAt(DOLLAR_TAG, text, i)) {
      const tag = matchAt(DOLLAR_TAG, text, i);
      const close = text.indexOf(tag, i + tag.length);
      i = close < 0 ? text.length : close + tag.length;
      type = 'string';
    } else if (matchAt(WORD, text, i)) {
      const word = matchAt(WORD, text, i);
      i += word.length;
      const upper = word.toUpperCase();
      if (KEYWORDS.has(upper)) type = 'keyword';
      else if (TYPES.has(upper)) type = 'type';
      else type = text[i] === '(' ? 'function' : 'word';
    } else if (/\d/.test(ch)) {
      i += matchAt(NUMBER, text, i).length;
      type = 'number';
    } else {
      i += 1;
    }
    tokens.push({ type, start, end: i });
  }
  return tokens;
}

/**
 * Splits a script into statements {text, start, end}. Knows MySQL's DELIMITER command and the
 * semicolons inside an SQLite trigger body.
 */
export function splitStatements(text, engine = 'mysql') {
  const statements = [];
  let delimiter = ';';
  let first = -1; // start of the current statement's first real token
  let last = 0;
  let words = [];
  let depth = 0;
  const finish = () => {
    if (first >= 0) statements.push({ text: text.slice(first, last), start: first, end: last });
    first = -1;
    words = [];
    depth = 0;
  };
  let tokens = tokenizeSql(text, engine);
  let index = 0;
  const jumpTo = (position) => {
    // A delimiter such as $$ or // may end in the middle of a token.
    while (index < tokens.length && tokens[index].start < position) index += 1;
    if (index < tokens.length ? tokens[index].start !== position : position < text.length) {
      tokens = tokenizeSql(text, engine, position);
      index = 0;
    }
  };
  while (index < tokens.length) {
    const token = tokens[index];
    if (token.type === 'space' || token.type === 'comment') {
      index += 1;
      continue;
    }
    const upper = token.type === 'string' || token.type === 'name' ? '' : text.slice(token.start, token.end).toUpperCase();
    if (engine === 'mysql' && first < 0 && upper === 'DELIMITER') {
      const newline = text.indexOf('\n', token.end);
      const lineEnd = newline < 0 ? text.length : newline;
      delimiter = text.slice(token.end, lineEnd).trim().split(/\s/)[0] || ';';
      jumpTo(lineEnd);
      continue;
    }
    if (upper && depth === 0 && text.startsWith(delimiter, token.start)) {
      finish();
      jumpTo(token.start + delimiter.length);
      continue;
    }
    // The delimiter may also be glued to a word: END$$
    const glued = delimiter !== ';' && upper ? text.slice(token.start, token.end).indexOf(delimiter) : -1;
    if (first < 0) first = token.start;
    last = glued > 0 ? token.start + glued : token.end;
    if (glued > 0) {
      jumpTo(last);
      continue;
    }
    if (engine === 'sqlite' && upper) {
      if (words.length < 3) words.push(upper);
      if (words[0] === 'CREATE' && words.includes('TRIGGER')) {
        if (upper === 'BEGIN' || upper === 'CASE') depth += 1;
        else if (upper === 'END' && depth > 0) depth -= 1;
      }
    }
    index += 1;
  }
  finish();
  return statements;
}

/** The statement the cursor is in, or the one before it when the cursor stands between two. */
export function statementAt(statements, position) {
  let found = statements[0] ?? null;
  for (const statement of statements) {
    if (statement.start <= position) found = statement;
  }
  return found;
}

/** The words of a statement outside any brackets, upper-cased. */
function outerWords(sql, engine) {
  const words = [];
  let depth = 0;
  for (const token of tokenizeSql(sql, engine)) {
    const text = sql.slice(token.start, token.end);
    if (text === '(') depth += 1;
    else if (text === ')') depth -= 1;
    else if (depth === 0 && ['keyword', 'type', 'word', 'function'].includes(token.type)) words.push(text.toUpperCase());
  }
  return words;
}

export function firstWord(sql, engine) {
  const token = tokenizeSql(sql, engine).find(t => t.type !== 'space' && t.type !== 'comment' && sql[t.start] !== '(');
  return token ? sql.slice(token.start, token.end).toUpperCase() : '';
}

/** Adds the row limit chosen in the toolbar to a SELECT that has none of its own. */
export function withLimit(sql, limit, engine) {
  const words = outerWords(sql, engine);
  if (!limit || !['SELECT', 'WITH'].includes(words[0])) return sql;
  if (['LIMIT', 'FETCH', 'INTO', 'FOR', 'LOCK', 'OFFSET', 'INSERT', 'UPDATE', 'DELETE', 'PROCEDURE'].some(w => words.includes(w))) return sql;
  if (!words.includes('SELECT')) return sql;
  return `${sql}\nLIMIT ${limit}`;
}

/** UPDATE or DELETE that touches every row, which is usually a mistake. */
export function touchesAllRows(sql, engine) {
  const words = outerWords(sql, engine);
  return ['UPDATE', 'DELETE'].includes(words[0]) && !['WHERE', 'LIMIT', 'JOIN'].some(w => words.includes(w));
}

function unquote(text) {
  const quote = text[0];
  return quote === '`' || quote === '"' ? text.slice(1, -1).replaceAll(quote + quote, quote) : text;
}

/** {schema, table} of a plain `SELECT * FROM table …`, whose rows can be edited; otherwise null. */
export function editableSource(sql, engine) {
  const tokens = tokenizeSql(sql, engine).filter(t => t.type !== 'space' && t.type !== 'comment');
  const text = index => (tokens[index] ? sql.slice(tokens[index].start, tokens[index].end) : '');
  if (text(0).toUpperCase() !== 'SELECT' || text(1) !== '*' || text(2).toUpperCase() !== 'FROM') return null;
  const isName = index => ['name', 'word', 'type', 'keyword'].includes(tokens[index]?.type);
  if (!isName(3)) return null;
  const dotted = text(4) === '.' && isName(5);
  let next = dotted ? 6 : 4;
  if (text(next).toUpperCase() === 'AS') next += 1;
  if (['name', 'word'].includes(tokens[next]?.type)) next += 1; // its alias
  const rest = tokens.slice(next).map(t => sql.slice(t.start, t.end).toUpperCase());
  if (rest.length && !['WHERE', 'ORDER', 'LIMIT'].includes(rest[0])) return null;
  if (['UNION', 'GROUP', 'EXCEPT', 'INTERSECT'].some(w => rest.includes(w))) return null;
  return dotted ? { schema: unquote(text(3)), table: unquote(text(5)) } : { schema: '', table: unquote(text(3)) };
}

const NEW_LINE = new Set(['SELECT', 'FROM', 'WHERE', 'GROUP', 'ORDER', 'HAVING', 'LIMIT', 'OFFSET', 'UNION', 'EXCEPT',
  'INTERSECT', 'VALUES', 'SET', 'INSERT', 'UPDATE', 'DELETE', 'LEFT', 'RIGHT', 'INNER', 'CROSS', 'FULL', 'NATURAL', 'JOIN',
  'ON', 'RETURNING']);
const JOIN_PREFIX = new Set(['LEFT', 'RIGHT', 'INNER', 'CROSS', 'FULL', 'NATURAL', 'OUTER']);

/** Puts each clause on its own line. Strings, names and comments stay exactly as written. */
export function beautifySql(sql, engine) {
  let out = '';
  let done = 0;
  for (const { text: statement, start, end } of splitStatements(sql, engine)) {
    // What stands between two statements may be comments or a DELIMITER command: keep it.
    const between = sql.slice(done, start);
    out += done && /^\s*;\s*$/.test(between) ? ';\n\n' : between;
    done = end;
    if (['CREATE', 'ALTER', 'DO'].includes(firstWord(statement, engine))) {
      out += statement; // bodies of routines have a layout of their own
      continue;
    }
    let line = '';
    let depth = 0;
    let previous = '';
    let space = false;
    for (const token of tokenizeSql(statement, engine)) {
      if (token.type === 'space') {
        space = true;
        continue;
      }
      const raw = statement.slice(token.start, token.end);
      const upper = raw.toUpperCase();
      const text = token.type === 'keyword' ? upper : raw;
      if (token.type === 'comment') {
        line += `${line && !line.endsWith('\n') ? (space ? ' ' : '') : ''}${raw}${raw.startsWith('/*') ? '' : '\n'}`;
        space = false;
        continue;
      }
      const joined = upper === 'JOIN' && JOIN_PREFIX.has(previous);
      const opens = depth === 0 && token.type === 'keyword' && NEW_LINE.has(upper) && !joined
        && !['DUPLICATE', 'FOR'].includes(previous) && !(upper === 'UPDATE' && previous === 'KEY')
        && !(upper === 'SET' && previous === 'CHARACTER') && !(upper === 'FROM' && previous === 'DELETE');
      const logical = depth === 0 && (upper === 'AND' || upper === 'OR');
      if (opens && line) line = `${line.trimEnd()}\n`;
      else if (logical) line = `${line.trimEnd()}\n    `;
      else if (space && line && !/\s$/.test(line)) line += ' ';
      if (raw === '(') depth += 1;
      if (raw === ')') depth = Math.max(0, depth - 1);
      line += text;
      previous = upper;
      space = false;
    }
    out += line.trimEnd();
  }
  return out + sql.slice(done);
}

export function changeKeywordCase(sql, upper, engine) {
  return tokenizeSql(sql, engine)
    .map(({ type, start, end }) => {
      const text = sql.slice(start, end);
      return type === 'keyword' || type === 'type' ? (upper ? text.toUpperCase() : text.toLowerCase()) : text;
    })
    .join('');
}

/** Comments the lines out, or back in when all of them are commented already. */
export function toggleComment(text) {
  const lines = text.split('\n');
  const used = lines.filter(line => line.trim());
  if (used.length && used.every(line => /^\s*--/.test(line))) {
    return lines.map(line => line.replace(/^(\s*)-- ?/, '$1')).join('\n');
  }
  return lines.map(line => (line.trim() ? `-- ${line}` : line)).join('\n');
}

/** The tables a statement names: [{schema, table, alias}]. */
export function namedTables(sql, engine) {
  const tokens = tokenizeSql(sql, engine).filter(t => t.type !== 'space' && t.type !== 'comment');
  const text = index => (tokens[index] ? sql.slice(tokens[index].start, tokens[index].end) : '');
  const isName = index => tokens[index] && (tokens[index].type === 'name' || tokens[index].type === 'word');
  const found = [];
  for (let i = 0; i < tokens.length; i += 1) {
    if (!['FROM', 'JOIN', 'UPDATE', 'INTO'].includes(text(i).toUpperCase()) || tokens[i].type !== 'keyword') continue;
    let at = i + 1;
    while (isName(at)) {
      const entry = { schema: '', table: unquote(text(at)), alias: '' };
      at += 1;
      if (text(at) === '.' && isName(at + 1)) {
        entry.schema = entry.table;
        entry.table = unquote(text(at + 1));
        at += 2;
      }
      if (text(at).toUpperCase() === 'AS') at += 1;
      if (isName(at)) {
        entry.alias = unquote(text(at));
        at += 1;
      }
      found.push(entry);
      if (text(at) !== ',') break;
      at += 1;
    }
  }
  return found;
}

/**
 * What could be typed at the cursor: {from, items: [{label, kind, detail}]}, where `from` is the
 * start of the text that the chosen item replaces. `catalog` is {schemas, tables, activeSchema}.
 */
export function completions(text, position, catalog, engine) {
  const token = tokenizeSql(text, engine).find(t => t.start < position && t.end >= position);
  if (token && ['string', 'comment', 'number'].includes(token.type)) return null;
  const from = position - (/[\p{L}_][\p{L}\p{N}_$]*$/u.exec(text.slice(0, position))?.[0].length ?? 0);
  const typed = text.slice(from, position).toLowerCase();
  const statement = statementAt(splitStatements(text, engine), position)?.text ?? '';
  const same = (a, b) => a.toLowerCase() === b.toLowerCase();
  const lookup = ({ schema, table }) => catalog.tables.find(t => same(t.name, table) && same(t.schema, schema || catalog.activeSchema || t.schema));
  const column = table => c => ({ label: c.name, kind: 'column', detail: `${table.name} · ${c.dataType}` });
  const owner = /([\p{L}_][\p{L}\p{N}_$]*|`[^`]+`|"[^"]+")\.$/u.exec(text.slice(0, from))?.[1];
  const named = namedTables(statement, engine);
  let items = [];
  if (owner) {
    const name = unquote(owner);
    const table = lookup(named.find(n => same(n.alias, name)) ?? named.find(n => same(n.table, name)) ?? { schema: '', table: name });
    items = table
      ? table.columns.map(column(table))
      : catalog.tables.filter(t => same(t.schema, name)).map(t => ({ label: t.name, kind: t.kind, detail: t.schema }));
  } else {
    const used = [...new Set(named.map(lookup).filter(Boolean))];
    items = [
      ...used.flatMap(t => t.columns.map(column(t))),
      ...named.filter(n => n.alias).map(n => ({ label: n.alias, kind: 'alias', detail: n.table })),
      ...catalog.tables.filter(t => t.schema === catalog.activeSchema).map(t => ({ label: t.name, kind: t.kind, detail: t.schema })),
      ...SQL_WORDS.map(word => ({ label: word, kind: 'keyword', detail: '' })),
      ...catalog.schemas.map(name => ({ label: name, kind: 'schema', detail: '' })),
    ];
  }
  const seen = new Set();
  const unique = items.filter(item => !seen.has(item.label) && seen.add(item.label));
  const starts = unique.filter(item => item.label.toLowerCase().startsWith(typed));
  const contains = unique.filter(item => item.kind !== 'keyword' && typed && !starts.includes(item) && item.label.toLowerCase().includes(typed));
  return { from, items: [...starts, ...contains].filter(item => item.label.toLowerCase() !== typed).slice(0, 12) };
}
