import test from 'node:test';
import assert from 'node:assert/strict';
import {
  beautifySql, changeKeywordCase, completions, editableSource, namedTables, splitStatements, statementAt, toggleComment, tokenizeSql, touchesAllRows,
  withLimit,
} from './sqlTools.js';

const texts = (sql, engine) => splitStatements(sql, engine).map(s => s.text);

test('tokens cover the text', () => {
  const sql = "SELECT a.b, 'x''y', `n`, 1.5 /* c */ FROM t -- end\n# more\n$x";
  for (const engine of ['mysql', 'postgres', 'sqlite']) {
    assert.equal(tokenizeSql(sql, engine).map(t => sql.slice(t.start, t.end)).join(''), sql);
  }
});

test('statements split outside strings and comments', () => {
  assert.deepEqual(texts("SELECT ';'; -- a;b\nSELECT 2 /* ; */;;\n SELECT 3"), ["SELECT ';'", 'SELECT 2', 'SELECT 3']);
  assert.deepEqual(texts("SELECT 'it\\'s; ok'; SELECT 1", 'mysql'), ["SELECT 'it\\'s; ok'", 'SELECT 1']);
  assert.deepEqual(texts("SELECT '\\'; SELECT 1", 'postgres'), ["SELECT '\\'", 'SELECT 1']);
  assert.deepEqual(texts("SELECT E'\\'; x'; SELECT 1", 'postgres'), ["SELECT E'\\'; x'", 'SELECT 1']);
  assert.deepEqual(texts(' -- only a comment'), []);
});

test('routine bodies stay in one piece', () => {
  const body = 'CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n  SELECT 2;\nEND';
  for (const mark of ['$$', '//', ';;']) {
    assert.deepEqual(texts(`DELIMITER ${mark}\n${body}${mark}\nDELIMITER ;\nCALL p();`), [body, 'CALL p()'], mark);
    assert.deepEqual(texts(`DELIMITER ${mark}\n${body} ${mark}\nDELIMITER ;\nCALL p();`), [body, 'CALL p()'], mark);
  }
  const fn = 'CREATE FUNCTION f() RETURNS int AS $b$ BEGIN RETURN 1; END; $b$ LANGUAGE plpgsql';
  assert.deepEqual(texts(`${fn}; SELECT f()`, 'postgres'), [fn, 'SELECT f()']);
  const trigger = "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET x = CASE WHEN 1 THEN 2 END; DELETE FROM b; END";
  assert.deepEqual(texts(`${trigger}; SELECT 1`, 'sqlite'), [trigger, 'SELECT 1']);
});

test('the statement at the cursor', () => {
  const sql = 'SELECT 1;\nSELECT 2;';
  const all = splitStatements(sql);
  assert.equal(statementAt(all, 3).text, 'SELECT 1');
  assert.equal(statementAt(all, 9).text, 'SELECT 1');
  assert.equal(statementAt(all, sql.length).text, 'SELECT 2');
  assert.equal(statementAt([], 0), null);
});

test('limit is only added where it belongs', () => {
  assert.equal(withLimit('SELECT * FROM t -- x', 10), 'SELECT * FROM t -- x\nLIMIT 10');
  assert.equal(withLimit('SELECT * FROM (SELECT 1 LIMIT 1) a', 10), 'SELECT * FROM (SELECT 1 LIMIT 1) a\nLIMIT 10');
  assert.equal(withLimit('WITH a AS (SELECT 1) SELECT * FROM a', 10), 'WITH a AS (SELECT 1) SELECT * FROM a\nLIMIT 10');
  for (const same of ['SELECT 1 LIMIT 5', 'SELECT * FROM t FOR UPDATE', 'SHOW TABLES', 'WITH a AS (SELECT 1) DELETE FROM t', 'UPDATE t SET a = 1']) {
    assert.equal(withLimit(same, 10), same);
  }
});

test('changes to every row are noticed', () => {
  assert.equal(touchesAllRows('DELETE FROM t'), true);
  assert.equal(touchesAllRows('UPDATE t SET a = (SELECT 1 WHERE 1)'), true);
  assert.equal(touchesAllRows('UPDATE t SET a = 1 WHERE id = 2'), false);
  assert.equal(touchesAllRows('SELECT 1'), false);
});

test('only plain table rows can be edited', () => {
  assert.deepEqual(editableSource('SELECT * FROM `my db`.`a``b` WHERE x = 1 LIMIT 5', 'mysql'), { schema: 'my db', table: 'a`b' });
  assert.deepEqual(editableSource('select * from users', 'mysql'), { schema: '', table: 'users' });
  assert.deepEqual(editableSource('select * from users as u where u.id = 1', 'mysql'), { schema: '', table: 'users' });
  for (const sql of ['SELECT a FROM t', 'SELECT * FROM a x, b', 'SELECT * FROM a, b', 'SELECT * FROM a JOIN b', 'SELECT * FROM (SELECT 1) x', 'SELECT * FROM a WHERE 1 UNION SELECT * FROM b']) {
    assert.equal(editableSource(sql, 'mysql'), null, sql);
  }
});

test('beautify keeps strings and is stable', () => {
  const sql = "select a, 'from  x' from t left join u on t.id=u.id where a = 1 and b in (select 1 from c) order by a; delete from t where id = 1";
  const pretty = beautifySql(sql, 'mysql');
  assert.equal(pretty, "SELECT a, 'from  x'\nFROM t\nLEFT JOIN u\nON t.id=u.id\nWHERE a = 1\n    AND b IN (SELECT 1 FROM c)\nORDER BY a;\n\nDELETE FROM t\nWHERE id = 1");
  assert.equal(beautifySql(pretty, 'mysql'), pretty);
  assert.equal(beautifySql('select 1 -- note\nfrom t', 'mysql'), 'SELECT 1 -- note\nFROM t');
  assert.equal(beautifySql('-- a\nselect 1 -- b\n; -- c\nselect 2;', 'mysql'), '-- a\nSELECT 1 -- b\n; -- c\nSELECT 2;');
  const routine = 'DELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; END$$\nDELIMITER ;\n';
  assert.equal(beautifySql(routine, 'mysql'), routine);
});

test('case and comments', () => {
  assert.equal(changeKeywordCase("select 'from' from t", true), "SELECT 'from' FROM t");
  assert.equal(toggleComment('a\n\nb'), '-- a\n\n-- b');
  assert.equal(toggleComment('-- a\n\n-- b'), 'a\n\nb');
});

test('completion knows tables, aliases and columns', () => {
  const catalog = {
    schemas: ['toko'],
    activeSchema: 'toko',
    tables: [
      { schema: 'toko', name: 'pelanggan', kind: 'table', columns: [{ name: 'id', dataType: 'int' }, { name: 'nama', dataType: 'text' }] },
      { schema: 'toko', name: 'pesanan', kind: 'table', columns: [{ name: 'total', dataType: 'int' }] },
    ],
  };
  const labels = (text) => {
    const at = text.indexOf('|');
    return completions(text.replace('|', ''), at, catalog, 'mysql')?.items.map(i => i.label) ?? null;
  };
  assert.deepEqual(labels('SELECT p.| FROM pelanggan p'), ['id', 'nama']);
  assert.deepEqual(labels('SELECT p.n| FROM toko.pelanggan AS p JOIN pesanan q'), ['nama']);
  assert.deepEqual(labels('SELECT * FROM toko.|'), ['pelanggan', 'pesanan']);
  assert.deepEqual(labels('SELECT * FROM pe|').slice(0, 2), ['pelanggan', 'pesanan']);
  assert.equal(labels("SELECT 'pe|'"), null);
  assert.deepEqual(namedTables('SELECT * FROM a x, b.c JOIN `d e` AS f ON 1', 'mysql'), [
    { schema: '', table: 'a', alias: 'x' }, { schema: 'b', table: 'c', alias: '' }, { schema: '', table: 'd e', alias: 'f' },
  ]);
});
