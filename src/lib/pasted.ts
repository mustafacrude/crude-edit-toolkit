/** Explorer's "Copy as path" wraps paths in quotes. */
const unquote = (s: string) => s.replace(/^"(.*)"$/, "$1");
const isUrl = (s: string) => /^https?:\/\/\S+$/i.test(s);
const isPath = (s: string) => /^[a-zA-Z]:[\\/]|^\\\\|^\//.test(s);

/** The links and file paths in pasted text, one per line, each once. */
export function readPasted(text: string): { urls: string[]; paths: string[] } {
  const lines = [
    ...new Set(text.split(/\r?\n/).map((l) => unquote(l.trim()))),
  ];
  return { urls: lines.filter(isUrl), paths: lines.filter(isPath) };
}
