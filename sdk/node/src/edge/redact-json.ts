// Edits of JSON text in place. An app can use a text that holds JSON as it is, so each byte outside
// an edited value must stay.

// A string ends at a quote after an even number of backslashes.
const PART = /"[^"\\]*(?:\\.[^"\\]*)*"|-?[0-9][0-9.eE+-]*|[[\]{},]/gs;
const NAMED = /\s*:/y;

/** Gets the names of the fields around a scalar, the nearest last, its text, and whether it is a
 *  number or an item of a list. Returns the new text. */
export type Edit = (names: string[], text: string, isNumber: boolean, inList: boolean) => string;

export const isJson = (text: string): boolean => {
  if (!/^\s*[[{]/.test(text)) return false;
  try {
    JSON.parse(text);
    return true;
  } catch {
    return false;
  }
};

/** Replaces the strings and numbers of the object or list in `text`. A list passes on the name of
 *  its field. A number that changes becomes a string. Null when `text` holds no object or list. */
export function editJson(text: string, edit: Edit): string | null {
  if (!isJson(text)) return null;
  let out = '';
  let copied = 0;
  const around: { names: string[]; list: boolean }[] = [];
  let names: string[] = [];
  for (const found of text.matchAll(PART)) {
    const [part] = found;
    if ('[]{},'.includes(part)) {
      if (part === '[' || part === '{') around.push({ names, list: part === '[' });
      else if (part !== ',') around.pop();
      names = around.at(-1)?.names ?? [];
      continue;
    }
    const isNumber = part[0] !== '"';
    // A number keeps its digits, since a long one changes when it is parsed.
    const value = isNumber ? part : JSON.parse(part) as string;
    const { names: outer, list } = around.at(-1)!;
    const end = found.index + part.length;
    NAMED.lastIndex = end;
    const isName = !list && NAMED.test(text);
    const edited = edit(isName ? [] : names, value, isNumber, list);
    if (isName) names = [...outer, value];
    if (edited === value) continue;
    out += text.slice(copied, found.index) + JSON.stringify(edited);
    copied = end;
  }
  return out + text.slice(copied);
}
