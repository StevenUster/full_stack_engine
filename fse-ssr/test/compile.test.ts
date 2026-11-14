// Builds fixtures/cases with Astro and checks what fse-ssr emitted: the Tera
// text of each page, the page as real Tera renders it (test/tera-render, when
// cargo is available), and that every page under fixtures/cases/errors fails
// the build with the message that says what to write instead.
//
// `bun run test` compiles fse-ssr first (the fixture loads dist/).
import { beforeAll, describe, expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("..", import.meta.url));
const FIXTURE = join(ROOT, "fixtures", "cases");
const RENDERER = join(ROOT, "test", "tera-render", "Cargo.toml");
const BUILD_TIMEOUT = 180_000;

function run(cmd: string, args: string[], options: { cwd: string; env?: Record<string, string>; input?: string }) {
  const res = spawnSync(cmd, args, {
    cwd: options.cwd,
    env: { ...process.env, ...options.env },
    input: options.input,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  return { status: res.status, out: `${res.stdout ?? ""}${res.stderr ?? ""}`, stdout: res.stdout ?? "" };
}

const bun = process.execPath;

function page(name: string): string {
  return readFileSync(join(FIXTURE, "dist", name, "index.html"), "utf8");
}

const cargoAvailable = run("cargo", ["--version"], { cwd: ROOT }).status === 0;

/** Renders each template with Tera 1.20 (as the framework does). */
function renderAll(jobs: { template: string; context: unknown }[]): { ok?: string; error?: string }[] {
  const res = run("cargo", ["run", "--quiet", "--manifest-path", RENDERER], {
    cwd: ROOT,
    input: JSON.stringify(jobs),
  });
  if (res.status !== 0) throw new Error(`tera-render failed:\n${res.out}`);
  return JSON.parse(res.stdout);
}

function render(name: string, context: unknown): string {
  const [result] = renderAll([{ template: page(name), context }]);
  if (result.error !== undefined) throw new Error(`Tera failed on ${name}: ${result.error}`);
  return result.ok!;
}

beforeAll(() => {
  if (!existsSync(join(FIXTURE, "node_modules"))) {
    const install = run(bun, ["install"], { cwd: FIXTURE });
    if (install.status !== 0) throw new Error(`bun install failed:\n${install.out}`);
  }
  rmSync(join(FIXTURE, "dist"), { recursive: true, force: true });
  const build = run(bun, ["run", "build"], { cwd: FIXTURE });
  if (build.status !== 0) throw new Error(`fixture build failed:\n${build.out}`);
  // Compiled here, under the setup's long timeout: on a fresh checkout the
  // first `cargo run` in a test would otherwise spend the test's 5 s on it.
  if (cargoAvailable) {
    const compile = run("cargo", ["build", "--quiet", "--manifest-path", RENDERER], { cwd: ROOT });
    if (compile.status !== 0) throw new Error(`tera-render build failed:\n${compile.out}`);
  }
}, BUILD_TIMEOUT);

describe("nested loops", () => {
  test("a child component's loop gets its own variable, the outer index is captured", () => {
    expect(page("loops")).toContain(
      '<ul id="child">{% for it0 in rows %}{% set ix0 = loop.index0 %}<li>' +
        "{% for it1 in it0.tags %}{% set ix1 = loop.index0 %}" +
        "<span>{{ ix0 }}.{{ ix1 }} {{ it1.name }} of {{ it0.title }};</span>{% endfor %}</li>{% endfor %}</ul>",
    );
    expect(page("loops")).toContain(
      "{% for it2 in rows %}{% set ix2 = loop.index0 %}<li>{% for it3 in it2.tags %}<b>{{ ix2 }}/{{ it3.name }}</b>",
    );
    // No capture when the index isn't read.
    expect(page("loops")).toContain('<ul id="no-index">{% for it4 in rows %}<li>{{ it4.title }}</li>{% endfor %}</ul>');
  });

  test.skipIf(!cargoAvailable)("renders each row with its own data", () => {
    const html = render("loops", {
      rows: [
        { title: "A", tags: [{ name: "t1" }, { name: "t2" }] },
        { title: "B", tags: [{ name: "t3" }] },
      ],
    });
    expect(html).toContain("<span>0.0 t1 of A;</span><span>0.1 t2 of A;</span></li><li><span>1.0 t3 of B;</span>");
    expect(html).toContain("<b>0/t1</b><b>0/t2</b></li><li><b>1/t3</b>");
    expect(html).toContain("<li>A</li><li>B</li>");
  });
});

describe("comparisons with null and undefined", () => {
  test("compile to Tera tests", () => {
    const html = page("nulls");
    const nil = (path: string, op: string) => `${path} | default(value='__fse_null__') | as_str ${op} '__fse_null__'`;
    expect(html).toContain(`{% if ${nil("item.deleted_at", "==")} %}<b>ACTIVE</b>{% endif %}`);
    expect(html).toContain(`{% if ${nil("item.deleted_at", "!=")} %}<i>DELETED</i>{% else %}<i>LIVE</i>{% endif %}`);
    expect(html).toContain("{% if user is undefined %}<b>ANON</b>{% endif %}{% if user is defined %}<b>SIGNEDIN</b>");
    expect(html).toContain(`{% if ${nil("item.deleted_at", "==")} and ${nil("item.count", "!=")} %}<b>BOTH</b>`);
    // Frontmatter JavaScript keeps its own semantics, and a frontmatter `if`
    // on `prop !== undefined` asks whether a value was passed.
    expect(html).toContain(
      "<p id=\"presence\"><em>{{ item.label }}</em><em>{{ fallback }}</em><em>{{ item.label | default(value='none') }}</em></p>",
    );
    expect(html).toContain("<b>JS-OK</b>");
    expect(html).not.toContain("JS-BROKEN");
  });

  test.skipIf(!cargoAvailable)("render what the context holds", () => {
    const shown = (context: { item: object; user?: object }) => {
      const html = render("nulls", { ...context, item: { label: "L", ...context.item }, fallback: "F" });
      return [...html.matchAll(/<[bi]>([A-Z-]+)<\/[bi]>/g)].map((m) => m[1]).sort();
    };
    expect(shown({ item: { deleted_at: null, count: 0 } })).toEqual(
      ["ACTIVE", "ANON", "BOTH", "HASCOUNT", "JS-OK", "LIVE", "NOTNULL", "REVERSED"],
    );
    expect(shown({ item: { deleted_at: "2026-01-01", count: null }, user: { sub: "1" } })).toEqual(
      ["DELETED", "JS-OK", "NOCOUNT", "SIGNEDIN"],
    );
    // A key missing from the context counts as null.
    expect(shown({ item: { deleted_at: null } })).toEqual(["ACTIVE", "ANON", "JS-OK", "LIVE", "NOCOUNT", "REVERSED"]);
  });
});

describe("arithmetic", () => {
  test("compiles to Tera math", () => {
    const html = page("math");
    expect(html).toContain("<li>{{ ix0 + 1 }}</li>");
    expect(html).toContain('href="?page={{ page - 1 }}"');
    expect(html).toContain('href="?page={{ page + 1 }}"');
    expect(html).toContain(
      "{{ page * 2 }}|{{ page / 2 }}|{{ page % 2 }}|{{ (page + 1) * 2 }}|{{ page - 2 }}|{{ page * (-1) }}|{{ page - (-1) }}",
    );
    expect(html).toContain("{{ rows | length - 1 }}|{{ rows | length * 2 }}");
    expect(html).toContain("{% if page - 1 > 0 %}<b>HASPREV</b>{% endif %}");
    expect(html).toContain("{% if page - 3 != 0 %}<b>NONZERO</b>{% else %}<b>ZERO</b>{% endif %}");
    // `+` with a string stays text concatenation; plain JS stays JS.
    expect(html).toContain('<span id="concat">#{{ page }}|{{ page }}!|{{ page }}{{ page }}</span>');
    expect(html).toContain('<span id="js">3|ab|-1</span>');
  });

  test.skipIf(!cargoAvailable)("renders the computed numbers", () => {
    const html = render("math", { rows: [{ title: "a" }, { title: "b" }, { title: "c" }], page: 3 });
    expect(html).toContain("<li>1</li><li>2</li><li>3</li>");
    expect(html).toContain('href="?page=2"');
    expect(html).toContain('href="?page=4"');
    expect(html).toContain('<span id="ops">6|1.5|1|8|1|-3|4</span>');
    expect(html).toContain('<span id="length">2|6</span>');
    expect(html).toContain("<b>HASPREV</b><b>ZERO</b>");
    expect(html).toContain('<span id="concat">#3|3!|33</span>');
  });
});

describe("page text is not Tera", () => {
  test("literal delimiters, scripts and styles are neutralized; set:html Tera stays live", () => {
    const html = page("escaping");
    expect(html).toContain('<p id="text">{{ "{{" }} donor_name }} {{ "{%" }} if x %} {{ "{#" }} note #} {{ "{" }}{{ t.greeting }}</p>');
    expect(html).toContain('title="{{ "{{" }} attr }}" data-x="{{ "{%" }} y %}"');
    expect(html).toContain('@media (min-width: 1px) {{ "{#" }}id');
    // The bundled script is minified to `class{#e=1;…}` and inlined.
    expect(html).toMatch(/<script type="module">[^<]*class\{\{ "\{#" \}\}/);
    expect(html).toContain('<p id="raw">{% raw %}<code>{{ spender.name }}</code>{% endraw %}</p>');
    expect(html).toContain('<tbody id="live">{{ html_rows | safe }}</tbody>');
    // A `??` fallback that went through a template literal and HTML escaping.
    expect(html).toContain("<p id=\"quoted\">{{ nickname | default(value='Hi') }}</p>");
  });

  test.skipIf(!cargoAvailable)("renders the page text as written", () => {
    const context = { t: { greeting: "Hello" }, html_rows: "<tr><td>row</td></tr>", nickname: "Ann" };
    const html = render("escaping", context);
    expect(html).toContain('<p id="text">{{ donor_name }} {% if x %} {# note #} {Hello</p>');
    expect(html).toContain('title="{{ attr }}" data-x="{% y %}"');
    expect(html).toContain("var e = class { #e = 0; get v() { return this.#e; } };");
    expect(html).toContain("@media (min-width: 1px) {#id { color: red; }}");
    expect(html).toMatch(/<script type="module">[^<]*class\{#e=1;/);
    expect(html).toContain("<code>{{ spender.name }}</code>");
    expect(html).toContain('<tbody id="live"><tr><td>row</td></tr></tbody>');
    expect(html).toContain('<p id="quoted">Ann</p>');
    expect(render("escaping", { ...context, nickname: null })).toContain('<p id="quoted">Hi</p>');
  });
});

describe("constructs that fail the build", () => {
  const cases: Record<string, string> = {
    "define-vars": 'Can\'t serialize "item.id"',
    "json-stringify": 'Can\'t serialize "item"',
    "spread-attributes": 'Can\'t enumerate "item"',
    "rest-destructuring": 'Can\'t enumerate "ssr()"',
    "math-string": '"-" with an SSR value needs a number or another SSR value on the other side, not "1"',
    "math-filter-order": "Tera can only do arithmetic on a filtered value",
    "null-relational": '"> null" has no meaning for an SSR value',
    "marker-as-data": 'Can\'t read ".name": this value is a server-side condition',
  };

  test("every error page has an expectation", () => {
    const pages = readdirSync(join(FIXTURE, "errors")).map((f) => f.replace(/\.astro$/, ""));
    expect(pages.sort()).toEqual(Object.keys(cases).sort());
  });

  for (const [name, message] of Object.entries(cases)) {
    test(
      name,
      () => {
        const dir = join(FIXTURE, ".error-build", name);
        rmSync(dir, { recursive: true, force: true });
        mkdirSync(join(dir, "src", "pages"), { recursive: true });
        cpSync(join(FIXTURE, "errors", `${name}.astro`), join(dir, "src", "pages", "index.astro"));
        const res = run(bun, ["run", "build"], {
          cwd: FIXTURE,
          env: { FSE_CASE_SRC: join(dir, "src"), FSE_CASE_OUT: join(dir, "dist") },
        });
        expect(res.status).not.toBe(0);
        expect(res.out).toContain(message);
        if (name === "define-vars" || name === "json-stringify" || name === "spread-attributes") {
          expect(res.out).toContain("pageProps()");
        }
      },
      BUILD_TIMEOUT,
    );
  }
});
