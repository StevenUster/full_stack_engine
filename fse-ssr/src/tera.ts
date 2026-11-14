/**
 * The Tera fse-ssr emits, and how it becomes a template.
 *
 * While Astro renders, fse-ssr never writes Tera delimiters. It writes
 * Unicode noncharacters (U+FDD0…U+FDD9 — reserved for internal use, never
 * valid in interchanged text) in their place. Once a page is rendered,
 * {@link finalizeTemplate} turns them into `{{ }}` / `{% %}`, and turns every
 * *other* `{{`, `{%` and `{#` of the page into literal text: page copy that
 * happens to contain Tera syntax (`{"{{ donor_name }}"}`), or an inlined
 * script whose minified code contains `{#` (a private class field), can no
 * longer open a Tera tag.
 *
 * Loop variables are emitted as numbered tokens too and get their final,
 * per-page names (`it0`, `it1`, … in document order) here, so a page's
 * template doesn't depend on which pages were built before it.
 */

/** `{{` */
export const OPEN_EXPR = "\uFDD0";
/** `}}` */
export const CLOSE_EXPR = "\uFDD1";
/** `{%` */
export const OPEN_TAG = "\uFDD2";
/** `%}` */
export const CLOSE_TAG = "\uFDD3";
/** `{#` — a Tera comment written deliberately, through `set:html`. */
export const OPEN_COMMENT = "\uFDD4";
/** `#}` */
export const CLOSE_COMMENT = "\uFDD5";
/** `LOOP_VAR <n> TOKEN_END` → the loop variable `it<k>`. */
export const LOOP_VAR = "\uFDD6";
/** `LOOP_INDEX <n> TOKEN_END` → the captured loop index `ix<k>`. */
export const LOOP_INDEX = "\uFDD7";
/**
 * `LOOP_INDEX_SET <n> TOKEN_END`, right after a loop's `for` tag →
 * `{% set ix<k> = loop.index0 %}` when the page reads that loop's index,
 * nothing otherwise.
 */
export const LOOP_INDEX_SET = "\uFDD8";
/** Ends a numbered token. */
export const TOKEN_END = "\uFDD9";

const SENTINELS = /[\uFDD0-\uFDD9]/;
const TOKENS = /([\uFDD6-\uFDD8])(\d+)\uFDD9/g;

const OPENERS: Record<string, [close: string, open: string, closeText: string]> = {
  [OPEN_EXPR]: [CLOSE_EXPR, "{{", "}}"],
  [OPEN_TAG]: [CLOSE_TAG, "{%", "%}"],
  [OPEN_COMMENT]: [CLOSE_COMMENT, "{#", "#}"],
};

/** `{{ x }}` as fse-ssr emits it at build time. */
export function exprTag(expr: string): string {
  return `${OPEN_EXPR} ${expr} ${CLOSE_EXPR}`;
}

/** `{% s %}` as fse-ssr emits it at build time. */
export function blockTag(statement: string): string {
  return `${OPEN_TAG} ${statement} ${CLOSE_TAG}`;
}

/**
 * Marks the Tera tags of hand-written template source (`set:html` content)
 * as deliberate: each complete `{{ … }}`, `{% … %}` and `{# … #}` becomes
 * live in the finished template. An opener without its closer stays text.
 */
export function liveTera(source: string): string {
  if (!source.includes("{")) return source;
  return source.replace(
    /\{\{([\s\S]*?)\}\}|\{%([\s\S]*?)%\}|\{#([\s\S]*?)#\}/g,
    (_m, expr: string | undefined, tag: string | undefined, comment: string | undefined) => {
      if (expr !== undefined) return `${OPEN_EXPR}${expr}${CLOSE_EXPR}`;
      if (tag !== undefined) return `${OPEN_TAG}${tag}${CLOSE_TAG}`;
      return `${OPEN_COMMENT}${comment}${CLOSE_COMMENT}`;
    },
  );
}

/** The `{{ "…" }}` that prints `text` (two characters of `{{`/`{%`/`{#`/`{`). */
const literal = (text: string) => `{{ "${text}" }}`;

/**
 * Astro HTML-escapes text and attribute values. A Tera expression that went
 * through a string first (a proxy in a template literal rendered as text)
 * arrives here escaped; inside a tag it is source, so it is unescaped.
 */
function unescapeTagSource(source: string): string {
  if (!source.includes("&")) return source;
  return source.replace(/&(amp|lt|gt|quot|#\d+|#x[0-9a-f]+);/gi, (entity, name: string) => {
    const key = name.toLowerCase();
    const named: Record<string, string> = { amp: "&", lt: "<", gt: ">", quot: '"' };
    if (key in named) return named[key];
    const code = key.startsWith("#x") ? parseInt(key.slice(2), 16) : parseInt(key.slice(1), 10);
    // Only what Astro's escaping produces; anything else is left alone.
    return [34, 38, 39, 60, 62].includes(code) ? String.fromCharCode(code) : entity;
  });
}

/** Sentinels as plain text: inside a `{% raw %}` block nothing is live. */
function plainText(text: string): string {
  if (!SENTINELS.test(text)) return text;
  let out = "";
  for (const ch of text) {
    const open = OPENERS[ch];
    if (open) out += open[1];
    else if (ch === CLOSE_EXPR) out += "}}";
    else if (ch === CLOSE_TAG) out += "%}";
    else if (ch === CLOSE_COMMENT) out += "#}";
    else out += ch;
  }
  return out;
}

const RAW_START = /\{%-?\s*raw\s*-?%\}/y;
const RAW_END = /\{%-?\s*endraw\s*-?%\}|\uFDD2\s*-?\s*endraw\s*-?\s*\uFDD3/g;
const RAW_STATEMENT = /^\s*-?\s*raw\s*-?\s*$/;

/**
 * Turns a page rendered by Astro into the Tera template the framework
 * loads. Idempotent only on its own input: never run it twice on a page.
 */
export function finalizeTemplate(page: string): string {
  if (!page.includes("{") && !SENTINELS.test(page)) return page;

  // Loop tokens → per-page names, numbered by first appearance (a loop's
  // `for` tag comes before any use of its variable or index).
  const numbers = new Map<string, number>();
  const indexRead = new Set<string>();
  for (const [, kind, id] of page.matchAll(TOKENS)) {
    if (!numbers.has(id)) numbers.set(id, numbers.size);
    if (kind === LOOP_INDEX) indexRead.add(id);
  }
  const src = page.replace(TOKENS, (_m, kind: string, id: string) => {
    const k = numbers.get(id);
    if (kind === LOOP_VAR) return `it${k}`;
    if (kind === LOOP_INDEX) return `ix${k}`;
    return indexRead.has(id) ? blockTag(`set ix${k} = loop.index0`) : "";
  });

  let out = "";
  let i = 0;
  const n = src.length;
  // Copies a `{% raw %}` block's body (from `from`) verbatim, then its end tag.
  const copyRawBody = (from: number) => {
    RAW_END.lastIndex = from;
    const end = RAW_END.exec(src);
    if (!end) {
      out += plainText(src.slice(from));
      return n;
    }
    out += plainText(src.slice(from, end.index)) + plainText(end[0]);
    return end.index + end[0].length;
  };

  while (i < n) {
    const ch = src[i];
    const opener = OPENERS[ch];
    if (opener) {
      const [close, openText, closeText] = opener;
      const end = src.indexOf(close, i + 1);
      if (end < 0) {
        throw new Error(`[fse-ssr] Unterminated Tera tag in the rendered page near: ${src.slice(i, i + 80)}`);
      }
      const body = unescapeTagSource(src.slice(i + 1, end));
      out += openText + body + closeText;
      i = end + 1;
      if (ch === OPEN_TAG && RAW_STATEMENT.test(body)) i = copyRawBody(i);
      continue;
    }
    if (ch === CLOSE_EXPR || ch === CLOSE_TAG || ch === CLOSE_COMMENT) {
      out += plainText(ch);
      i++;
      continue;
    }
    if (ch === "{") {
      RAW_START.lastIndex = i;
      const raw = RAW_START.exec(src);
      if (raw) {
        // A `{% raw %}` block written as text (the pre-0.4 way to show
        // Tera samples): already literal for Tera, kept as it is.
        out += raw[0];
        i = copyRawBody(i + raw[0].length);
        continue;
      }
      const next = src[i + 1];
      if (next === "{" || next === "%" || next === "#") {
        out += literal(ch + next);
        i += 2;
        continue;
      }
      if (next !== undefined && OPENERS[next]) {
        // `{` right before a tag would read as `{{{`.
        out += literal("{");
        i++;
        continue;
      }
    }
    out += ch;
    i++;
  }
  return out;
}
