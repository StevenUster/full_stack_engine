/**
 * fse-ssr build-time runtime.
 *
 * `ssr<T>()` returns proxies that stand in for server data while Astro
 * renders the static HTML. Interpolating a proxy emits the matching Tera
 * expression (`{{ path }}`); `.map()` emits a `{% for %}` loop. Comparisons,
 * arithmetic and conditionals can't be intercepted by proxies (JS operators
 * aren't overloadable), so the fse-ssr Astro integration rewrites the
 * compiled template's expressions to the `__fse*` helpers below, which fall
 * back to plain JavaScript semantics whenever no SSR placeholder is involved.
 *
 * Tera delimiters are written as placeholders (see `./tera.ts`) and become
 * `{{ }}` / `{% %}` once the page is rendered; any other `{{`, `{%`, `{#` of
 * the page stays literal text.
 *
 * This module runs only while Astro renders (build / dev server) — it never
 * ships to the browser. Island code reads values from the package's `/client`
 * entry.
 */
import {
  addAttribute as astroAddAttribute,
  markHTMLString,
  unescapeHTML as astroUnescapeHTML,
} from "astro/runtime/server/index.js";

import {
  LOOP_INDEX,
  LOOP_INDEX_SET,
  LOOP_VAR,
  TOKEN_END,
  blockTag,
  exprTag,
  liveTera,
} from "./tera.js";
import type { GlobalSsrContext, Ssr } from "./types";

// `Translations` must be re-exported (not just used internally by
// `GlobalSsrContext`) so the fse-ssr Astro integration's generated
// `declare module ".../ssr" { interface Translations {...} }` — which merges
// with whatever this module actually exports under that name — has a real
// export to merge into.
export type { GlobalSsrContext, Ssr, SsrList, SsrValue, Translations } from "./types";

const KIND = Symbol("fse-ssr.kind");
const EXPR = Symbol("fse-ssr.expr");
const MATH = Symbol("fse-ssr.math");

/**
 * Conditions are kept as trees because the emitted conditions avoid
 * parentheses, so precedence and negation are resolved at emit time
 * (De Morgan, operator inversion) instead of with `(` `)`.
 */
type CondNode =
  | { k: "truthy"; expr: string }
  | { k: "cmp"; op: string; l: string; r: string }
  /** `x is defined` (`is: true`) / `x is undefined`. */
  | { k: "defined"; expr: string; is: boolean }
  /** `x` is null or missing (`is: true`) / has a value. */
  | { k: "nil"; expr: string; is: boolean }
  | { k: "and" | "or"; parts: CondNode[] }
  | { k: "not"; part: CondNode };

/**
 * `js` is what the expression means at build time, kept for frontmatter `if`
 * statements: `if (prop !== undefined)` asks whether a value was passed (an
 * SSR value always is), while `{prop !== undefined && …}` in the template is
 * a server-side test. Only comparisons with null/undefined have one.
 */
interface CondMarker {
  [KIND]: "cond";
  node: CondNode;
  js: { value: unknown } | undefined;
}

interface LogicMarker {
  [KIND]: "logic";
  op: "and" | "or";
  left: unknown;
  value: unknown;
  js: { value: unknown } | undefined;
}

interface TernaryMarker {
  [KIND]: "ternary";
  cond: CondNode;
  cons: unknown;
  alt: unknown;
}

interface BlockMarker {
  [KIND]: "block";
  parts: unknown[];
}

class FseSsrError extends Error {
  constructor(message: string) {
    super(`[fse-ssr] ${message}`);
    this.name = "FseSsrError";
  }
}

function kindOf(v: unknown): string | undefined {
  if (v === null || (typeof v !== "object" && typeof v !== "function")) {
    return undefined;
  }
  return (v as Record<symbol, string>)[KIND];
}

const isProxy = (v: unknown) => kindOf(v) === "value";
const isMarker = (v: unknown) => kindOf(v) !== undefined;

function exprOfProxy(v: unknown): string {
  return (v as Record<symbol, string>)[EXPR];
}

/** The arithmetic tree behind a proxy made by `+ - * / %`, if it is one. */
function mathOf(v: unknown): MathNode | undefined {
  return isProxy(v) ? (v as Record<symbol, MathNode | undefined>)[MATH] : undefined;
}

/** A proxy for a plain path (`row.title`), not a filtered or computed expression. */
function isPathProxy(v: unknown): boolean {
  return isProxy(v) && !mathOf(v) && !exprOfProxy(v).includes("|");
}

const raw = (s: string) => markHTMLString(s);

const OPAQUE =
  "is a server-side condition (a comparison, `&&`, `||` or `? :` involving an SSR value): " +
  "it can only be rendered in the template or used as an attribute value, not read at build time. " +
  "For a build-time choice use an `if` statement on build-time values.";

/**
 * Markers stand for expressions the server evaluates; reading them as data
 * at build time (`.name`, string conversion, JSON) would silently give
 * `undefined` / `[object Object]`, so it fails the build instead.
 */
function opaque<T extends object>(marker: T): T {
  return new Proxy(marker, {
    get(target, key) {
      if (typeof key === "symbol") {
        if (key === Symbol.toPrimitive) {
          return () => {
            throw new FseSsrError(`This value ${OPAQUE} It can't be turned into text.`);
          };
        }
        return (target as Record<symbol, unknown>)[key];
      }
      if (Object.prototype.hasOwnProperty.call(target, key)) {
        return (target as Record<string, unknown>)[key];
      }
      // Probed by Astro's renderer: answer like a plain object.
      if (key === "then" || key === "getReader") return undefined;
      if (key === "toString" || key === "valueOf" || key === "toJSON") {
        return () => {
          throw new FseSsrError(`This value ${OPAQUE} It can't be turned into text or JSON.`);
        };
      }
      if (key in Object.prototype) return (target as Record<string, unknown>)[key];
      throw new FseSsrError(`Can't read ".${key}": this value ${OPAQUE}`);
    },
  });
}

/** The build-time value of `v`, when it has one (see {@link CondMarker}). */
function buildTimeValue(v: unknown): { value: unknown } | undefined {
  const kind = kindOf(v);
  if (kind === undefined) return { value: v };
  if (kind === "cond" || kind === "logic") return (v as CondMarker | LogicMarker).js;
  return undefined;
}

// ─── Tera expression helpers ────────────────────────────────────────────────

/** Serializes a build-time literal for use inside a Tera expression. */
function teraLiteral(v: unknown): string {
  if (isProxy(v)) return exprOfProxy(v);
  if (typeof v === "string") {
    if (!/^[^'\\\n\r]*$/.test(v)) {
      throw new FseSsrError(
        `String literal ${JSON.stringify(v)} can't be used in an SSR expression (quotes/backslashes are not supported).`,
      );
    }
    return `'${v}'`;
  }
  if (typeof v === "number" && Number.isFinite(v)) return String(v);
  if (typeof v === "boolean") return v ? "true" : "false";
  throw new FseSsrError(
    `Value of type ${typeof v} can't be used in an SSR expression.`,
  );
}

/**
 * Truthiness test for a bare value: guarded with `default(value=false)` so a
 * key that is absent from the request context reads as false instead of
 * failing the whole render.
 */
function bareCond(expr: string): string {
  return expr.includes("|") ? expr : `${expr} | default(value=false)`;
}

/** Condition tree for anything usable as a boolean. */
function condNodeOf(v: unknown): CondNode {
  switch (kindOf(v)) {
    case "value":
      // A number is truthy unless it is 0 (or NaN, which Tera never equals).
      if (mathOf(v)) return { k: "cmp", op: "!=", l: exprOfProxy(v), r: "0" };
      return { k: "truthy", expr: bareCond(exprOfProxy(v)) };
    case "cond":
      return (v as CondMarker).node;
    case "logic": {
      const m = v as LogicMarker;
      return { k: m.op, parts: [condNodeOf(m.left), condNodeOf(m.value)] };
    }
    default:
      throw new FseSsrError(
        "This value can't be used as a server-side condition. Use an SSR value or a comparison of SSR values.",
      );
  }
}

const INVERTED_OP: Record<string, string> = {
  "==": "!=",
  "!=": "==",
  "<": ">=",
  ">=": "<",
  ">": "<=",
  "<=": ">",
};

function negate(n: CondNode): CondNode {
  switch (n.k) {
    case "truthy":
      return { k: "not", part: n };
    case "not":
      return n.part;
    case "cmp":
      return { ...n, op: INVERTED_OP[n.op] };
    case "defined":
    case "nil":
      return { ...n, is: !n.is };
    case "and":
      return { k: "or", parts: n.parts.map(negate) };
    case "or":
      return { k: "and", parts: n.parts.map(negate) };
  }
}

function flatten(k: "and" | "or", parts: CondNode[]): CondNode[] {
  return parts.flatMap((p) => (p.k === k ? flatten(k, p.parts) : [p]));
}

/**
 * The value no server context holds: `x | default(value=NIL)` is NIL exactly
 * when `x` is null or missing (Tera's `default` replaces both). `as_str`
 * makes the comparison string-to-string, because Tera answers `false` to
 * both `==` and `!=` when only one side is a number.
 */
const NIL = "'__fse_null__'";

/**
 * Emits a Tera condition. Tera's precedence matches JS (`and` binds tighter
 * than `or`); an `or` nested inside an `and` would need parentheses and fails
 * the build.
 */
function renderCond(n: CondNode): string {
  switch (n.k) {
    case "truthy":
      return n.expr;
    case "cmp":
      return `${n.l} ${n.op} ${n.r}`;
    case "defined":
      return `${n.expr} is ${n.is ? "defined" : "undefined"}`;
    case "nil":
      return `${n.expr} | default(value=${NIL}) | as_str ${n.is ? "==" : "!="} ${NIL}`;
    case "not":
      return n.part.k === "truthy" ? `not ${n.part.expr}` : renderCond(negate(n.part));
    case "or":
      return flatten("or", n.parts).map(renderCond).join(" or ");
    case "and": {
      const parts = flatten("and", n.parts);
      if (parts.some((p) => p.k === "or")) {
        throw new FseSsrError(
          "`(a || b) && c` can't be expressed in Tera (it has no grouping parentheses). " +
            "Distribute the condition, e.g. `(a && c) || (b && c)`, or compute a flag in the service.",
        );
      }
      return parts.map(renderCond).join(" and ");
    }
  }
}

/** Tera condition string for anything usable as a boolean. */
function condExprOf(v: unknown): string {
  return renderCond(condNodeOf(v));
}

// ─── Arithmetic ─────────────────────────────────────────────────────────────

/**
 * An arithmetic expression over SSR values. Kept as a tree so parentheses
 * are emitted only where precedence needs them. Tera groups math with `( )`,
 * but a filtered value (`rows | length`, `x | default(...)`) can't stand
 * inside them, and Tera reads `F | f op …` as `F | f op (…)` — so a
 * filtered value works only as the left operand of the outermost operator.
 */
type MathOperand =
  | { k: "leaf"; text: string; filtered: boolean }
  | { k: "math"; node: MathNode };

interface MathNode {
  op: "+" | "-" | "*" | "/" | "%";
  l: MathOperand;
  r: MathOperand;
}

const PRECEDENCE: Record<MathNode["op"], number> = { "+": 1, "-": 1, "*": 2, "/": 2, "%": 2 };

function mathOperand(v: unknown, op: string): MathOperand {
  const node = mathOf(v);
  if (node) return { k: "math", node };
  if (isProxy(v)) {
    const text = exprOfProxy(v);
    return { k: "leaf", text, filtered: text.includes("|") };
  }
  if (typeof v === "number" && Number.isFinite(v)) {
    const text = String(v);
    if (/e/i.test(text)) {
      throw new FseSsrError(`${text} can't be written in Tera (no exponent notation); use a smaller number.`);
    }
    return { k: "leaf", text: v < 0 ? `(${text})` : text, filtered: false };
  }
  const shown = typeof v === "string" ? JSON.stringify(v) : String(v);
  throw new FseSsrError(
    `"${op}" with an SSR value needs a number or another SSR value on the other side, not ${shown}.`,
  );
}

/** Renders an operand without filters; `null` if it has one. */
function renderPlain(o: MathOperand, parentOp: MathNode["op"], isLeft: boolean): string | null {
  if (o.k === "leaf") return o.filtered ? null : o.text;
  const l = renderPlain(o.node.l, o.node.op, true);
  const r = renderPlain(o.node.r, o.node.op, false);
  if (l === null || r === null) return null;
  const prec = PRECEDENCE[o.node.op];
  const parens = isLeft ? prec < PRECEDENCE[parentOp] : prec <= PRECEDENCE[parentOp];
  return parens ? `(${l} ${o.node.op} ${r})` : `${l} ${o.node.op} ${r}`;
}

/** The Tera text for the tree; `null` when Tera can't parse it as meant. */
function renderMath(node: MathNode): string | null {
  const l =
    node.l.k === "leaf" ? node.l.text : renderPlain(node.l, node.op, true);
  const r = renderPlain(node.r, node.op, false);
  return l === null || r === null ? null : `${l} ${node.op} ${r}`;
}

function mathProxy(op: MathNode["op"], l: unknown, r: unknown): unknown {
  let node: MathNode = { op, l: mathOperand(l, op), r: mathOperand(r, op) };
  let text = renderMath(node);
  if (text === null && (op === "+" || op === "*")) {
    // Commutative: a filtered value moves to the front (`2 * rows.length`).
    node = { op, l: node.r, r: node.l };
    text = renderMath(node);
  }
  if (text === null) {
    throw new FseSsrError(
      "Tera can only do arithmetic on a filtered value (`.length`, `??`) as `value op rest`, " +
        "e.g. `rows.length - 1` or `rows.length * (a + b)`. Reorder the expression or compute the number in the service.",
    );
  }
  return valueProxy(text, node);
}

// ─── Value proxies ──────────────────────────────────────────────────────────

const IDENT = /^[A-Za-z_][A-Za-z0-9_]*$/;
// A proxy coerced to a string and used as a computed key, e.g.
// `t.roles[row.role]` where `row.role` is itself an SSR value.
const COERCED_KEY = /^\uFDD0 (.+) \uFDD1$/;

/** Every loop gets its own variable, also when its body is another component. */
let loopCount = 0;

const NOT_SERIALIZABLE =
  "SSR values only exist on the server, so they can't be serialized or enumerated while the page is built " +
  "(JSON.stringify, define:vars, island props, `{...value}` spreads, Object.keys, rest destructuring). " +
  "Bind each value where it is used (`data-id={row.id}`, `title={row.title}`), pass the value itself as a prop " +
  "(`row={row}`), or read the data in the browser with `pageProps()` from \"fse-ssr/client\".";

function valueProxy(expr: string, math?: MathNode): unknown {
  return new Proxy(
    {},
    {
      get(_target, key) {
        if (key === KIND) return "value";
        if (key === EXPR) return expr;
        if (key === MATH) return math;
        if (key === Symbol.toPrimitive || key === "toString" || key === "valueOf") {
          return () => exprTag(expr);
        }
        // Safety net: if a proxy reaches Astro's renderer unwrapped, Astro
        // treats anything tagged HTMLString as raw markup and stringifies it,
        // which yields the correct `{{ path }}` output.
        if (key === Symbol.toStringTag) return "HTMLString";
        if (typeof key === "symbol") return undefined;
        // Astro probes children for these; answering with a child proxy
        // would make it await / stream us.
        if (key === "then" || key === "getReader") return undefined;
        if (key === "toJSON") {
          return () => {
            throw new FseSsrError(`Can't serialize "${expr}". ${NOT_SERIALIZABLE}`);
          };
        }
        if (math) {
          throw new FseSsrError(
            `Can't use ".${key}" on the arithmetic expression "${expr}".`,
          );
        }
        if (key === "map") {
          return (cb: (item: unknown, index: unknown, list: unknown) => unknown) =>
            loopBlock(expr, cb);
        }
        if (key === "length") return valueProxy(`${expr} | length`);
        if (expr.includes("|")) {
          throw new FseSsrError(
            `Can't access ".${String(key)}" on the filtered expression "${expr}".`,
          );
        }
        const coerced = COERCED_KEY.exec(key);
        if (coerced) {
          if (!/^[^\s|]+$/.test(coerced[1])) {
            throw new FseSsrError(
              `"${coerced[1]}" can't be used as a computed key on "${expr}"; Tera only indexes with a plain SSR value.`,
            );
          }
          return valueProxy(`${expr}[${coerced[1]}]`);
        }
        if (IDENT.test(key) || /^\d+$/.test(key)) {
          return valueProxy(expr === "" ? key : `${expr}.${key}`);
        }
        throw new FseSsrError(
          `"${key}" is not a valid SSR property name (on "${expr}").`,
        );
      },
      has(_target, key) {
        return typeof key !== "symbol" && key !== "then" && key !== "getReader";
      },
      ownKeys() {
        throw new FseSsrError(`Can't enumerate "${expr || "ssr()"}". ${NOT_SERIALIZABLE}`);
      },
    },
  );
}

function block(parts: unknown[]): BlockMarker {
  return opaque<BlockMarker>({ [KIND]: "block", parts });
}

function loopBlock(
  listExpr: string,
  cb: (item: unknown, index: unknown, list: unknown) => unknown,
): BlockMarker {
  // Numbered tokens, named per page once it is rendered (it0, it1, …): a
  // child component's loop renders after this function has returned, so a
  // depth counter would hand it the variable of the loop it sits in.
  const id = loopCount++;
  const item = `${LOOP_VAR}${id}${TOKEN_END}`;
  const body = cb(
    valueProxy(item),
    // The index is captured into its own variable (when the page reads it),
    // so an inner loop doesn't hide it behind its own `loop.index0`.
    valueProxy(`${LOOP_INDEX}${id}${TOKEN_END}`),
    valueProxy(listExpr),
  );
  return block([
    raw(blockTag(`for ${item} in ${listExpr}`)),
    raw(`${LOOP_INDEX_SET}${id}${TOKEN_END}`),
    body,
    raw(blockTag("endfor")),
  ]);
}

/**
 * Typed SSR placeholders for the page's render context. Interpolate them in
 * the template like ordinary values; the built HTML contains the matching
 * Tera expressions and the server substitutes the real data per request.
 */
export function ssr<T = Record<string, never>>(): Ssr<T & GlobalSsrContext> {
  return valueProxy("") as Ssr<T & GlobalSsrContext>;
}

// ─── Helpers injected by the build-time transform ───────────────────────────
// Each helper preserves plain JavaScript semantics when no SSR placeholder is
// involved, so rewriting every expression in a compiled .astro module is safe.

/** Renders one interpolated template chunk. */
export function __fseChunk(v: unknown): unknown {
  switch (kindOf(v)) {
    case undefined:
      return v;
    case "value":
      return raw(exprTag(exprOfProxy(v)));
    case "block":
      return (v as BlockMarker).parts.map(__fseChunk);
    case "logic": {
      const m = v as LogicMarker;
      if (m.op === "and") {
        return __fseChunk(
          block([raw(blockTag(`if ${condExprOf(m.left)}`)), m.value, raw(blockTag("endif"))]),
        );
      }
      // `{a || fallback}`: render `a` when truthy, the fallback otherwise.
      if (!isProxy(m.left)) {
        throw new FseSsrError(
          '"cond || fallback" needs an SSR value on the left to know what to render when it is truthy.',
        );
      }
      return __fseChunk(
        block([
          raw(
            blockTag(`if ${condExprOf(m.left)}`) +
              exprTag(exprOfProxy(m.left)) +
              blockTag("else"),
          ),
          m.value,
          raw(blockTag("endif")),
        ]),
      );
    }
    case "ternary": {
      const m = v as TernaryMarker;
      return __fseChunk(
        block([
          raw(blockTag(`if ${renderCond(m.cond)}`)),
          m.cons,
          raw(blockTag("else")),
          m.alt,
          raw(blockTag("endif")),
        ]),
      );
    }
    default:
      throw new FseSsrError(
        "A bare comparison can't be rendered as content. Use `{cond && <...>}` or `{cond ? a : b}`.",
      );
  }
}

/**
 * `set:html={…}` — the one place a page writes Tera itself: a string's
 * `{{ }}`, `{% %}` and `{# #}` tags stay live (`set:html={"{{ rows | safe }}"}`,
 * `<Fragment set:html={"{% raw %}"} />`). Everywhere else they are text.
 */
export function __fseSetHtml(value: unknown): unknown {
  if (typeof value === "string") return raw(liveTera(value));
  return astroUnescapeHTML(value);
}

// Keep in sync with Astro's boolean-attribute list (runtime/server/render/util.js).
const BOOLEAN_ATTRS =
  /^(?:allowfullscreen|async|autofocus|autoplay|checked|controls|default|defer|disabled|disablepictureinpicture|disableremoteplayback|formnovalidate|hidden|inert|loop|muted|nomodule|novalidate|open|playsinline|readonly|required|reversed|scoped|seamless|selected|itemscope)$/i;

function attrText(v: unknown): string {
  if (isProxy(v)) return exprTag(exprOfProxy(v));
  if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
    return String(v).replace(/&/g, "&#38;").replace(/"/g, "&#34;");
  }
  throw new FseSsrError(
    `Value of type ${typeof v} can't be rendered inside an SSR attribute.`,
  );
}

/** Drop-in replacement for Astro's `addAttribute` that understands SSR markers. */
export function __fseAddAttribute(
  value: unknown,
  key: string,
  shouldEscape?: boolean,
  tagName?: string,
): unknown {
  const kind = kindOf(value);
  if (kind === undefined) {
    if (key === "class:list" && Array.isArray(value)) {
      value = value.map((entry) =>
        isProxy(entry) ? exprTag(exprOfProxy(entry)) : entry,
      );
    }
    return astroAddAttribute(value, key, shouldEscape, tagName);
  }

  if (BOOLEAN_ATTRS.test(key)) {
    return raw(blockTag(`if ${condExprOf(value)}`) + ` ${key}` + blockTag("endif"));
  }
  if (kind === "value") {
    return raw(` ${key}="${exprTag(exprOfProxy(value))}"`);
  }
  if (kind === "ternary") {
    const m = value as TernaryMarker;
    return raw(
      ` ${key}="${blockTag(`if ${renderCond(m.cond)}`)}${attrText(m.cons)}${blockTag("else")}${attrText(m.alt)}${blockTag("endif")}"`,
    );
  }
  throw new FseSsrError(
    `This SSR expression can't be used for the "${key}" attribute.`,
  );
}

const TERA_CMP: Record<string, string> = {
  "===": "==",
  "==": "==",
  "!==": "!=",
  "!=": "!=",
  "<": "<",
  "<=": "<=",
  ">": ">",
  ">=": ">=",
};

/**
 * `x === null`, `x == undefined`, … The server's JSON has no `undefined`: a
 * value is null, missing from the context, or set. `== null`, `=== null` and
 * `== undefined` test "null or missing" (Tera can't tell them apart in one
 * test); `=== undefined` tests "missing" exactly.
 */
function nilCondition(op: string, value: unknown, nil: null | undefined, js: boolean): unknown {
  const shown = nil === null ? "null" : "undefined";
  if (op !== "===" && op !== "!==" && op !== "==" && op !== "!=") {
    throw new FseSsrError(`"${op} ${shown}" has no meaning for an SSR value.`);
  }
  const expr = isPathProxy(value) ? exprOfProxy(value) : "";
  // A condition, a number computed in Tera or a value with a `default` is
  // never null on the server either: the build-time answer is the answer.
  if (expr === "") return js;
  const equal = op === "===" || op === "==";
  const node: CondNode =
    nil === undefined && (op === "===" || op === "!==")
      ? { k: "defined", expr, is: !equal }
      : { k: "nil", expr, is: equal };
  return opaque<CondMarker>({ [KIND]: "cond", node, js: { value: js } });
}

/** `a === b`, `a < b`, … — compiles to a Tera comparison when SSR values are involved. */
export function __fseBin(op: string, l: unknown, r: unknown): unknown {
  if (isMarker(l) || isMarker(r)) {
    const teraOp = TERA_CMP[op];
    if (!teraOp) {
      throw new FseSsrError(`Operator "${op}" is not supported on SSR values.`);
    }
    if (l === null || l === undefined) return nilCondition(op, r, l, jsCompare(op, l, r) as boolean);
    if (r === null || r === undefined) return nilCondition(op, l, r, jsCompare(op, l, r) as boolean);
    return opaque<CondMarker>({
      [KIND]: "cond",
      node: { k: "cmp", op: teraOp, l: teraLiteral(l), r: teraLiteral(r) },
      js: undefined,
    });
  }
  return jsCompare(op, l, r);
}

function jsCompare(op: string, l: unknown, r: unknown): unknown {
  /* eslint-disable eqeqeq */
  switch (op) {
    case "===":
      return l === r;
    case "!==":
      return l !== r;
    case "==":
      return l == r;
    case "!=":
      return l != r;
    case "<":
      return (l as number) < (r as number);
    case "<=":
      return (l as number) <= (r as number);
    case ">":
      return (l as number) > (r as number);
    case ">=":
      return (l as number) >= (r as number);
    default:
      throw new FseSsrError(`Unknown operator "${op}".`);
  }
  /* eslint-enable eqeqeq */
}

const isText = (v: unknown) => typeof v === "string" || v instanceof String;

/**
 * `a + b`, `a - b`, `a * b`, `a / b`, `a % b` — Tera arithmetic when an SSR
 * value is involved. `+` with a string on either side stays JavaScript string
 * concatenation (the SSR value prints as its `{{ … }}` tag), so
 * `"#" + row.id` keeps working as text.
 */
export function __fseMath(op: string, l: unknown, r: unknown): unknown {
  if (isMarker(l) || isMarker(r)) {
    if (op === "+" && (isText(l) || isText(r))) {
      return String(l) + String(r);
    }
    if (op === "**") {
      throw new FseSsrError('Tera has no "**" operator; compute the power in the service.');
    }
    for (const side of [l, r]) {
      if (isMarker(side) && !isProxy(side)) {
        throw new FseSsrError(`"${op}" can't be applied to a condition; use SSR values or numbers.`);
      }
    }
    if (op !== "+" && op !== "-" && op !== "*" && op !== "/" && op !== "%") {
      throw new FseSsrError(`Unknown operator "${op}".`);
    }
    return mathProxy(op, l, r);
  }
  /* eslint-disable @typescript-eslint/no-explicit-any */
  const a = l as any;
  const b = r as any;
  switch (op) {
    case "+":
      return a + b;
    case "-":
      return a - b;
    case "*":
      return a * b;
    case "/":
      return a / b;
    case "%":
      return a % b;
    case "**":
      return a ** b;
    default:
      throw new FseSsrError(`Unknown operator "${op}".`);
  }
  /* eslint-enable @typescript-eslint/no-explicit-any */
}

/** `-x` / `+x` — negation becomes Tera arithmetic for SSR values. */
export function __fseUnary(op: string, v: unknown): unknown {
  if (isMarker(v)) {
    if (op === "-" && isProxy(v)) return mathProxy("*", v, -1);
    throw new FseSsrError(
      `Unary "${op}" can't be applied to an SSR value at build time` +
        (op === "+" ? " (the server should send a number)." : "."),
    );
  }
  /* eslint-disable @typescript-eslint/no-explicit-any */
  return op === "-" ? -(v as any) : +(v as any);
  /* eslint-enable @typescript-eslint/no-explicit-any */
}

/** `a && b` / `a || b` with a lazily evaluated right side. */
export function __fseLogic(op: "&&" | "||", l: unknown, rThunk: () => unknown): unknown {
  if (isMarker(l)) {
    const value = rThunk();
    const left = buildTimeValue(l);
    const right = buildTimeValue(value);
    let js: { value: unknown } | undefined;
    if (left && (op === "&&" ? !left.value : left.value)) js = left;
    else if (left && right) js = right;
    return opaque<LogicMarker>({
      [KIND]: "logic",
      op: op === "&&" ? "and" : "or",
      left: l,
      value,
      js,
    });
  }
  if (op === "&&") return l ? rThunk() : l;
  return l ? l : rThunk();
}

/** `t ? a : b` — compiles to `{% if %}…{% else %}…{% endif %}` for SSR tests. */
export function __fseCond(
  test: unknown,
  consThunk: () => unknown,
  altThunk: () => unknown,
): unknown {
  if (isMarker(test)) {
    return opaque<TernaryMarker>({
      [KIND]: "ternary",
      cond: condNodeOf(test),
      cons: consThunk(),
      alt: altThunk(),
    });
  }
  return test ? consThunk() : altThunk();
}

/** `!x` — compiles to `not (…)` for SSR values. */
export function __fseNot(v: unknown): unknown {
  if (isMarker(v)) {
    const js = buildTimeValue(v);
    return opaque<CondMarker>({
      [KIND]: "cond",
      node: negate(condNodeOf(v)),
      js: js && { value: !js.value },
    });
  }
  return !v;
}

/** `a ?? b` — compiles to Tera's `default` filter for SSR values. */
export function __fseNullish(l: unknown, rThunk: () => unknown): unknown {
  if (isProxy(l) && !mathOf(l)) {
    return valueProxy(`${exprOfProxy(l)} | default(value=${teraLiteral(rThunk())})`);
  }
  if (isMarker(l)) {
    throw new FseSsrError('"??" is only supported directly on SSR values.');
  }
  return l ?? rThunk();
}

/**
 * Guards build-time `if` statements against accidental SSR-value tests. A
 * comparison with null/undefined is answered at build time ("was a value
 * passed?"); anything else that depends on server data fails the build.
 */
export function __fseGuardIf(test: unknown): unknown {
  if (isMarker(test)) {
    const js = buildTimeValue(test);
    if (js) return js.value;
    throw new FseSsrError(
      "SSR values can't drive build-time `if` statements in frontmatter. " +
        "Move the condition into the template: {cond && <...>} or {cond ? a : b}.",
    );
  }
  return test;
}
