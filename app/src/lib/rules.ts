// The user's own web server rules of a site: ready-made examples and simple
// colouring for the editor.

export interface Example {
  label: string;
  text: string;
}

const IMAGES = "\\.(png|jpe?g|gif|webp|svg|ico)$";

const EXAMPLES: Record<string, Example[]> = {
  nginx: [
    { label: "Allow other origins", text: `add_header Access-Control-Allow-Origin "*" always;` },
    { label: "Large uploads", text: "# PHP has its own limit, upload_max_filesize.\nclient_max_body_size 64m;" },
    { label: "Cache images", text: `location ~* ${IMAGES} {\n    expires 7d;\n}` },
    { label: "Redirect a page", text: "location = /old-page {\n    return 301 /new-page;\n}" },
    { label: "WordPress subfolder", text: "location /blog/ {\n    try_files $uri $uri/ /blog/index.php?$query_string;\n}" },
  ],
  apache: [
    { label: "Allow other origins", text: `Header always set Access-Control-Allow-Origin "*"` },
    { label: "Cache images", text: `<FilesMatch "${IMAGES}">\n    Header set Cache-Control "max-age=604800"\n</FilesMatch>` },
    { label: "Redirect a page", text: "Redirect 301 /old-page /new-page" },
  ],
};

export const examples = (server: string): Example[] => EXAMPLES[server] ?? [];

/** `rules` with an example after them, a blank line between. */
export function withExample(rules: string, example: Example): string {
  const before = rules.trimEnd();
  return `${before ? `${before}\n\n` : ""}${example.text}\n`;
}

export interface Token {
  text: string;
  kind?: "comment" | "string" | "name";
}

/** Comments, quoted text, and the first word of each directive. */
export function tokens(text: string): Token[] {
  const out: Token[] = [];
  const plain = (s: string) => s && out.push({ text: s });
  let at = 0;
  for (const m of text.matchAll(/(#[^\n]*)|("(?:\\.|[^"\\\n])*")|((?<=^|[\n;{}])[ \t]*)(<?\/?[A-Za-z_]\w*)/g)) {
    plain(text.slice(at, m.index));
    at = m.index + m[0].length;
    if (m[1]) out.push({ text: m[1], kind: "comment" });
    else if (m[2]) out.push({ text: m[2], kind: "string" });
    else {
      plain(m[3] ?? "");
      out.push({ text: m[4] ?? "", kind: "name" });
    }
  }
  plain(text.slice(at));
  return out;
}

/** Edits that are not saved yet and the rules they started from, by site and
 *  server, so that looking at another page does not lose them. */
export const drafts = new Map<string, { text: string; was: string }>();
