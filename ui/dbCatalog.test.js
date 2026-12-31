import test from 'node:test';
import assert from 'node:assert/strict';
import { adminPages, createStatement, exportSql, quoteText, resultText, searchQuery, tableDetails, tableStatement } from './dbCatalog.js';
import { splitStatements } from './sqlTools.js';

// Not in every Node version that can run the other tests.
const sqlite = await import('node:sqlite').catch(() => null);

function open() {
  const db = new sqlite.DatabaseSync(':memory:');
  const run = async (sql) => {
    const rows = db.prepare(sql).all();
    return { columns: Object.keys(rows[0] ?? {}), rows: rows.map(row => Object.values(row)) };
  };
  return { db, run };
}

const items = {
  schema: 'main', name: 'a"b', kind: 'table',
  columns: [{ name: 'id', dataType: 'INTEGER', pk: true }, { name: 'isi', dataType: 'BLOB' }, { name: 'teks', dataType: 'TEXT' }],
};

test('sqlite: every catalogue query runs and an export builds the same data', { skip: !sqlite }, async () => {
  const { db, run } = open();
  db.exec(`CREATE TABLE "a""b" (id INTEGER PRIMARY KEY, isi BLOB, teks TEXT);
    CREATE INDEX i ON "a""b" (teks);
    CREATE TABLE log (x);
    CREATE TRIGGER t AFTER INSERT ON "a""b" BEGIN INSERT INTO log VALUES (new.id); END;
    CREATE VIEW v AS SELECT id FROM "a""b";
    INSERT INTO "a""b" VALUES (1, x'00ff', 'it''s; -- \\'), (2, NULL, NULL);`);
  for (const sql of Object.values(tableDetails('sqlite', items))) await run(sql);
  for (const page of adminPages('sqlite')) for (const sql of page.queries) assert.ok((await run(sql)).rows.length, sql);
  assert.equal((await run(tableDetails('sqlite', items).indexes)).rows[0][1], 'teks');
  assert.equal((await run(searchQuery('sqlite', items, "it's", 5))).rows.length, 1);
  assert.equal((await run(searchQuery('sqlite', items, '%', 5))).rows.length, 0);
  assert.match(await createStatement('sqlite', run, items), /^CREATE TABLE/);

  const tables = [items, { schema: 'main', name: 'v', kind: 'view', columns: [] }];
  const script = (await exportSql('sqlite', run, { tables, structure: true, data: true, drop: true })).join('');
  const copy = open();
  copy.db.exec('CREATE TABLE log (x)');
  for (const statement of splitStatements(script, 'sqlite')) copy.db.exec(statement.text);
  const all = 'SELECT id, hex(isi), teks FROM "a""b" ORDER BY id';
  assert.deepEqual((await copy.run(all)).rows, (await run(all)).rows);
  assert.equal((await copy.run('SELECT * FROM v')).rows.length, 2);
  assert.equal((await copy.run('SELECT * FROM log')).rows.length, 0);
});

test('statements for the editor and exports of a result', () => {
  const table = { schema: 's', name: 't', columns: [{ name: 'a', pk: true }, { name: 'b' }] };
  assert.equal(tableStatement('mysql', table, 'delete'), 'DELETE FROM `s`.`t`\nWHERE `a` = ?;');
  assert.equal(quoteText('mysql', "a\\'b"), "'a\\\\''b'");
  const result = { columns: ['a', 'b'], rows: [[1, 'x,"y"\r\n'], [null, "it's"]], name: table };
  assert.equal(resultText('mysql', 'csv', result), 'a,b\n1,"x,""y""\r\n"\n,it\'s');
  assert.equal(resultText('mysql', 'sql', result).split('\n').at(-1), "INSERT INTO `s`.`t` (`a`, `b`) VALUES (NULL, 'it''s');");
  assert.deepEqual(JSON.parse(resultText('mysql', 'json', result))[1], { a: null, b: "it's" });
});
