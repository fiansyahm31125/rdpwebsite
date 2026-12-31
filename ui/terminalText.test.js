import test from 'node:test';
import assert from 'node:assert/strict';
import xterm from '@xterm/xterm';
import { isPasswordPrompt } from './mcpInput.js';
import { terminalText } from './terminalText.js';

// A real xterm buffer, so a call its API does not have fails here.
async function bufferWith(output) {
  const term = new xterm.Terminal({ cols: 80, rows: 10 });
  await new Promise(resolve => term.write(output, resolve));
  return term.buffer.active;
}

test('reads the terminal without the empty rows below the cursor', async () => {
  const buffer = await bufferWith('$ pwd\r\n/home/crab\r\n\r\n$ ');
  assert.equal(terminalText(buffer, 100), '$ pwd\n/home/crab\n\n$ ');
});

test('keeps only the last lines, including those scrolled out of view', async () => {
  const buffer = await bufferWith(Array.from({ length: 30 }, (_, index) => `baris ${index}`).join('\r\n'));
  assert.equal(terminalText(buffer, 2), 'baris 28\nbaris 29');
  assert.equal(terminalText(buffer, 100).split('\n').length, 30);
});

test('an empty terminal reads as empty text', async () => {
  assert.equal(terminalText(await bufferWith(''), 100), '');
});

test('a password prompt read from the terminal is recognised, and a shell prompt is not', async () => {
  const git = await bufferWith("Username for 'https://github.com': crab\r\nPassword for 'https://crab@github.com': ");
  assert.equal(isPasswordPrompt(terminalText(git, 20)), true);
  const shell = await bufferWith('Password: \r\n[crab@server ~]$ ');
  assert.equal(isPasswordPrompt(terminalText(shell, 20)), false);
});
