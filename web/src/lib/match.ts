// Finding commands by what is typed, for the palette.

/** Whether the letters of `word` occur in `text` in that order. */
export function scattered(word: string, text: string): boolean {
  let from = 0;
  for (const letter of word) {
    from = text.indexOf(letter, from) + 1;
    if (from === 0) return false;
  }
  return true;
}

/**
 * The entries a query finds, best first. Every word typed must occur.
 * Matches at the start of the label come first, then the other exact
 * ones, then those where a word of three or more letters only has its
 * letters in order ("rchk" for "Re-check").
 */
export function ranked<T extends { label: string; hint?: string }>(entries: T[], query: string): T[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const scored: [number, T][] = [];
  for (const entry of entries) {
    const label = entry.label.toLowerCase();
    const text = `${label} ${(entry.hint ?? '').toLowerCase()}`;
    if (words.every((word) => text.includes(word))) {
      scored.push([words.length > 0 && label.startsWith(words[0]) ? 0 : 1, entry]);
    } else if (words.every((word) => text.includes(word) || (word.length >= 3 && scattered(word, label)))) {
      scored.push([2, entry]);
    }
  }
  return scored.sort(([a], [b]) => a - b).map(([, entry]) => entry);
}
