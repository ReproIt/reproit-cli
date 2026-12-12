// The CLI prints its `reproit <id>` and `keep` commands for a POSIX shell (design,
// "Debugging"). A Windows path has `\`, so the CLI quotes it. A test that
// compares or runs a printed command must quote and split as the shell does.

/** An argument as the CLI prints it: the rule of `answer::quoted`. */
export function shellQuoted(text: string): string {
  if (/^[A-Za-z0-9_./=:@%+,-]+$/.test(text)) return text;
  return `'${text.replaceAll("'", "'\\''")}'`;
}

/** The arguments that a POSIX shell reads from a printed command: words split
 * at spaces, single quotes, and `\` outside quotes. */
export function shellWords(command: string): string[] {
  const words: string[] = [];
  let word: string | undefined;
  for (let at = 0; at < command.length; at += 1) {
    const char = command.charAt(at);
    if (char === " ") {
      if (word !== undefined) words.push(word);
      word = undefined;
    } else if (char === "'") {
      const end = command.indexOf("'", at + 1);
      if (end < 0) throw new Error(`no closing quote in ${command}`);
      word = (word ?? "") + command.slice(at + 1, end);
      at = end;
    } else if (char === "\\") {
      at += 1;
      word = (word ?? "") + command.charAt(at);
    } else {
      word = (word ?? "") + char;
    }
  }
  if (word !== undefined) words.push(word);
  return words;
}
