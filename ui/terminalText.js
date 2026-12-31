// The last maxLines lines of an xterm buffer, without the empty rows below the cursor.
export function terminalText(buffer, maxLines) {
  const lines = [];
  for (let index = 0; index < buffer.length; index += 1) {
    lines.push(buffer.getLine(index)?.translateToString(true) ?? '');
  }
  while (lines.length && !lines.at(-1)) lines.pop();
  return lines.slice(-maxLines).join('\n');
}
