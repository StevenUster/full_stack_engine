/**
 * fse-ssr Astro integration.
 *
 * Astro compiles each .astro file to a JS module whose template is a tagged
 * template literal — conditionals, comparisons and attribute values appear in
 * it as plain JS expressions. This integration rewrites those expressions to
 * the `__fse*` helpers exported from this package's `/ssr` entry, which keep
 * normal JavaScript semantics unless an SSR placeholder is involved, in which
 * case they emit Tera syntax into the built HTML.
 *
 * It also generates a `Translations` declaration-merge file from the app's
 * locale JSON so `t.*` accesses are type-checked per app, and implements
 * theme inheritance: the project's `theme.json` names a parent theme, whose
 * pages are built into this project with this project's overrides of any
 * parent component/layout/style/asset applied (see `themeResolverPlugin`).
 */
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  writeFileSync,
} from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

import _generate from "@babel/generator";
import { parse } from "@babel/parser";
import _traverse from "@babel/traverse";
import * as t from "@babel/types";

const traverse = _traverse.default ?? _traverse;
const generate = _generate.default ?? _generate;

// Read once so the injected helper import always matches this package's
// actual published name, even if it's renamed later.
const PKG_NAME = JSON.parse(
  readFileSync(fileURLToPath(new URL("./package.json", import.meta.url)), "utf8"),
).name;
const SSR_SPECIFIER = `${PKG_NAME}/ssr`;

const HELPERS = [
  "__fseChunk",
  "__fseAddAttribute",
  "__fseSetHtml",
  "__fseBin",
  "__fseMath",
  "__fseUnary",
  "__fseLogic",
  "__fseCond",
  "__fseNot",
  "__fseNullish",
  "__fseGuardIf",
];

const BIN_OPS = new Set(["===", "!==", "==", "!=", "<", "<=", ">", ">="]);
const MATH_OPS = new Set(["+", "-", "*", "/", "%", "**"]);
// `a += b` → `a = __fseMath("+", a, b)`, for plain variables only (a member
// target would be evaluated twice).
const MATH_ASSIGN_OPS = new Map([
  ["+=", "+"],
  ["-=", "-"],
  ["*=", "*"],
  ["/=", "/"],
  ["%=", "%"],
  ["**=", "**"],
]);

/** True if the expression awaits/yields at its own function level (thunking it would be invalid). */
function containsAwaitOrYield(path) {
  let found = false;
  path.traverse({
    AwaitExpression() {
      found = true;
    },
    YieldExpression() {
      found = true;
    },
    Function(p) {
      p.skip();
    },
  });
  return found;
}

export function transformAstroModule(code) {
  if (!code.includes("astro/compiler-runtime")) return null;

  const ast = parse(code, {
    sourceType: "module",
    plugins: ["typescript", "jsx"],
  });

  let renderLocal = null;
  let addAttributeLocal = null;
  let unescapeHTMLLocal = null;
  for (const node of ast.program.body) {
    if (node.type === "ImportDeclaration" && node.source.value === "astro/compiler-runtime") {
      for (const spec of node.specifiers) {
        if (spec.type === "ImportSpecifier" && spec.imported.type === "Identifier") {
          if (spec.imported.name === "render") renderLocal = spec.local.name;
          if (spec.imported.name === "addAttribute") addAttributeLocal = spec.local.name;
          if (spec.imported.name === "unescapeHTML") unescapeHTMLLocal = spec.local.name;
        }
      }
    }
  }
  if (!renderLocal) return null;

  let used = false;
  const injected = new WeakSet();
  const helperCall = (name, args) => {
    used = true;
    const node = t.callExpression(t.identifier(name), args);
    injected.add(node);
    return node;
  };
  const thunk = (expr) => t.arrowFunctionExpression([], expr);

  traverse(ast, {
    // Wrap every `${…}` slot of the render template so proxies and markers
    // become raw Tera output instead of reaching Astro's renderer directly.
    TaggedTemplateExpression(path) {
      const tag = path.node.tag;
      if (tag.type !== "Identifier" || tag.name !== renderLocal) return;
      path.node.quasi.expressions = path.node.quasi.expressions.map((expr) =>
        injected.has(expr) ? expr : helperCall("__fseChunk", [expr]),
      );
    },
    CallExpression(path) {
      const callee = path.node.callee;
      if (callee.type !== "Identifier" || injected.has(path.node)) return;
      // `set:html={…}` compiles to `unescapeHTML(…)`: the one place a page
      // writes Tera itself, kept live by `__fseSetHtml`.
      const helper =
        addAttributeLocal && callee.name === addAttributeLocal
          ? "__fseAddAttribute"
          : unescapeHTMLLocal && callee.name === unescapeHTMLLocal
            ? "__fseSetHtml"
            : null;
      if (helper) {
        path.node.callee = t.identifier(helper);
        injected.add(path.node);
        used = true;
      }
    },
    BinaryExpression(path) {
      const { operator, left, right } = path.node;
      if (left.type === "PrivateName") return;
      const helper = BIN_OPS.has(operator) ? "__fseBin" : MATH_OPS.has(operator) ? "__fseMath" : null;
      if (!helper) return;
      path.replaceWith(helperCall(helper, [t.stringLiteral(operator), left, right]));
    },
    AssignmentExpression(path) {
      const op = MATH_ASSIGN_OPS.get(path.node.operator);
      if (!op || path.node.left.type !== "Identifier") return;
      const target = path.node.left;
      path.replaceWith(
        t.assignmentExpression(
          "=",
          target,
          helperCall("__fseMath", [t.stringLiteral(op), t.cloneNode(target), path.node.right]),
        ),
      );
    },
    LogicalExpression(path) {
      if (containsAwaitOrYield(path.get("right"))) return;
      const { operator, left, right } = path.node;
      if (operator === "&&" || operator === "||") {
        path.replaceWith(
          helperCall("__fseLogic", [t.stringLiteral(operator), left, thunk(right)]),
        );
      } else if (operator === "??") {
        path.replaceWith(helperCall("__fseNullish", [left, thunk(right)]));
      }
    },
    ConditionalExpression(path) {
      if (
        containsAwaitOrYield(path.get("consequent")) ||
        containsAwaitOrYield(path.get("alternate"))
      ) {
        return;
      }
      path.replaceWith(
        helperCall("__fseCond", [
          path.node.test,
          thunk(path.node.consequent),
          thunk(path.node.alternate),
        ]),
      );
    },
    UnaryExpression(path) {
      if (injected.has(path.node)) return;
      const { operator, argument } = path.node;
      if (operator === "!") {
        path.replaceWith(helperCall("__fseNot", [argument]));
      } else if (operator === "-" || operator === "+") {
        if (argument.type === "NumericLiteral" || argument.type === "BigIntLiteral") return;
        path.replaceWith(helperCall("__fseUnary", [t.stringLiteral(operator), argument]));
      }
    },
    // SSR values are only meaningful inside the template; a build-time `if`
    // testing one would silently take the truthy branch, so fail loudly.
    IfStatement(path) {
      if (injected.has(path.node.test)) return;
      path.node.test = helperCall("__fseGuardIf", [path.node.test]);
    },
  });

  if (!used) return null;

  ast.program.body.unshift(
    t.importDeclaration(
      HELPERS.map((h) => t.importSpecifier(t.identifier(h), t.identifier(h))),
      t.stringLiteral(SSR_SPECIFIER),
    ),
  );

  return generate(ast, { retainLines: false }, code);
}

function vitePlugin() {
  return {
    name: PKG_NAME,
    enforce: "post",
    transform(code, id) {
      // The bare .astro id is the compiled component; variants with a query
      // (?astro&type=script/style) are extracted assets and must stay untouched.
      if (!id.endsWith(".astro")) return null;
      const result = transformAstroModule(code);
      return result ? { code: result.code, map: result.map ?? null } : null;
    },
  };
}

function tsType(value) {
  if (typeof value === "string") return "string";
  if (typeof value === "number") return "number";
  if (typeof value === "boolean") return "boolean";
  if (value && typeof value === "object" && !Array.isArray(value)) {
    // An empty section is filled per app (e.g. the framework's `models` and
    // `roles`), so generic pages may index it with runtime keys.
    if (Object.keys(value).length === 0) return "Record<string, any>";
    const fields = Object.entries(value)
      .map(([k, v]) => `${JSON.stringify(k)}: ${tsType(v)};`)
      .join(" ");
    return `{ ${fields} }`;
  }
  return "unknown";
}

// Generated into the *consuming* project's `.astro/` (Astro's own convention
// for build-generated type files — gitignored, regenerated on every run),
// never into this package, since the shape is app-specific.
function generateTranslationTypes(rootUrl, localesPath, defaultLocale, logger, moduleLocaleDirs = []) {
  const localeFile = fileURLToPath(new URL(`${localesPath}/${defaultLocale}.json`, rootUrl));
  const outFile = fileURLToPath(new URL("./.astro/fse-ssr-translations.d.ts", rootUrl));
  let locale;
  try {
    locale = JSON.parse(readFileSync(localeFile, "utf8"));
  } catch (err) {
    logger.warn(`Could not read ${localeFile}: ${err.message} — t.* will be untyped.`);
    locale = null;
  }
  // Modules' keys too, layered the way the framework does: modules first,
  // the app's file over them.
  for (const dir of [...moduleLocaleDirs].reverse()) {
    const file = join(dir, `${defaultLocale}.json`);
    if (!locale || !existsSync(file)) continue;
    try {
      locale = deepMerge(JSON.parse(readFileSync(file, "utf8")), locale);
    } catch (err) {
      logger.warn(`Could not read ${file}: ${err.message}`);
    }
  }
  const body = locale ? tsType(locale) : "Record<string, unknown>";
  // Declaration merging: augments the `Translations` interface this package
  // exports from its `/ssr` entry, instead of exporting an app-specific type
  // from a generically-published package.
  const content =
    `// Generated by ${PKG_NAME} from ${localesPath}/${defaultLocale}.json — do not edit.\n` +
    `import "${SSR_SPECIFIER}";\n\n` +
    `declare module "${SSR_SPECIFIER}" {\n` +
    `  interface Translations ${body}\n` +
    `}\n`;
  try {
    if (readFileSync(outFile, "utf8") === content) return;
  } catch {
    // First run: the file (and possibly `.astro/`) doesn't exist yet.
  }
  mkdirSync(dirname(outFile), { recursive: true });
  writeFileSync(outFile, content);
}

/** `over` deep-merged onto `base` (objects merge, everything else replaces). */
function deepMerge(base, over) {
  if (!base || typeof base !== "object" || Array.isArray(base)) return over;
  if (!over || typeof over !== "object" || Array.isArray(over)) return over;
  const out = { ...base };
  for (const [key, value] of Object.entries(over)) {
    out[key] = key in base ? deepMerge(base[key], value) : value;
  }
  return out;
}

/** Reads a `theme.json` manifest, or `null` when the directory has none. */
function readManifest(dir) {
  const file = join(dir, "theme.json");
  if (!existsSync(file)) return null;
  try {
    return JSON.parse(readFileSync(file, "utf8"));
  } catch (err) {
    throw new Error(`${PKG_NAME}: invalid ${file}: ${err.message}`);
  }
}

function realDir(dir) {
  try {
    return realpathSync(dir);
  } catch {
    return resolve(dir);
  }
}

/**
 * The directory of the theme named `name` that sits next to `fromDir` — another
 * theme of the same app `themes/` folder — or `null`.
 */
function siblingTheme(fromDir, name) {
  const self = realDir(fromDir);
  const folder = dirname(self);
  let entries;
  try {
    entries = readdirSync(folder, { withFileTypes: true });
  } catch {
    return null;
  }
  for (const entry of entries) {
    if (!entry.isDirectory() || entry.name.startsWith(".")) continue;
    const dir = join(folder, entry.name);
    if (dir === self) continue;
    try {
      if (readManifest(dir)?.name === name) return dir;
    } catch {
      // A sibling with a broken theme.json is not the one we're after.
    }
  }
  return null;
}

/**
 * The theme chain this project builds, child first: the project itself,
 * then every ancestor named by `theme.json` `parent` fields. A parent is a
 * sibling theme folder (`themes/app` extending `themes/base`, read live
 * from disk), else an installed package resolved from the theme that
 * extends it (so a theme's own dependencies are found), or a path starting
 * with "." or "/".
 * Ancestors without Astro sources (`src/`) end source-level inheritance —
 * the framework still falls back to their *built* templates at runtime.
 */
function resolveThemeChain(rootDir, logger) {
  const self = readManifest(rootDir);
  const chain = [
    { name: self?.name ?? "(app)", dir: realDir(rootDir), srcDir: realDir(join(rootDir, "src")) },
  ];
  let manifest = self;
  let fromDir = rootDir;
  const seen = new Set([chain[0].name]);
  while (manifest?.parent) {
    const parent = manifest.parent;
    let dir;
    if (parent.startsWith(".") || parent.startsWith("/")) {
      dir = resolve(fromDir, parent);
    } else if ((dir = siblingTheme(fromDir, parent))) {
      // Found next to the theme that extends it.
    } else {
      try {
        const require = createRequire(join(fromDir, "package.json"));
        dir = dirname(require.resolve(`${parent}/package.json`));
      } catch {
        throw new Error(
          `${PKG_NAME}: theme "${manifest.name}" extends "${parent}", which is neither a ` +
            `theme folder next to it nor installed (add it as a dependency).`,
        );
      }
    }
    const parentManifest = readManifest(dir);
    const name = parentManifest?.name ?? parent;
    if (seen.has(name)) {
      throw new Error(`${PKG_NAME}: theme inheritance cycle at "${name}".`);
    }
    seen.add(name);
    if (!existsSync(join(dir, "src"))) {
      logger.info(
        `Theme "${name}" ships no Astro sources — its templates are inherited at runtime only.`,
      );
      break;
    }
    chain.push({ name, dir: realDir(dir), srcDir: realDir(join(dir, "src")) });
    manifest = parentManifest;
    fromDir = dir;
  }
  return chain;
}

const stripQuery = (id) => id.split("?")[0];

/** Index of the layer whose `src/` contains `file`, or -1. */
function layerOf(layers, file) {
  return layers.findIndex(
    (layer) => file === layer.srcDir || file.startsWith(layer.srcDir + sep),
  );
}

/**
 * Every source layer, most specific first: the project, then the app's
 * modules (in `fse.toml` order), then the parent themes. A file of a more
 * specific layer at the same `src/`-relative path wins.
 */
function sourceLayers(chain, modules) {
  return [
    chain[0],
    ...modules.filter((m) => m.srcDir).map((m) => ({ ...m, module: true })),
    ...chain.slice(1),
  ];
}

/**
 * WordPress-style template parts for Astro themes. When a file of a less
 * specific layer (a parent theme, a module) imports another file of its
 * own `src/` (a relative import like `../components/Card.astro`), the most
 * specific layer that has a file at the same `src/`-relative path wins — so
 * a child theme overrides a parent's component, layout, stylesheet or
 * asset just by creating it, and a module can do the same for its parent
 * themes.
 *
 * `@parent/...` resolves to the `src/` of the importing theme's parent (a
 * module's parent is the project's) and is never redirected, so an override
 * can wrap the original it replaces. `@theme/...` is the most specific
 * layer's file at that path — how a module page uses the app's layout.
 */
function themeResolverPlugin(chain, layers) {
  return {
    name: `${PKG_NAME}:themes`,
    enforce: "pre",
    async resolveId(source, importer, options) {
      if (!importer || source.startsWith("\0") || importer.startsWith("\0")) return null;
      const importerFile = stripQuery(importer);
      const importerLayer = layerOf(layers, importerFile);

      if (source === "@theme" || source.startsWith("@theme/")) {
        const rel = source.slice("@theme/".length);
        for (const layer of layers) {
          const candidate = join(layer.srcDir, rel);
          if (existsSync(candidate)) return candidate;
        }
        this.error(`"${source}" imported from ${importerFile}: no theme has src/${rel}.`);
      }

      if (source === "@parent" || source.startsWith("@parent/")) {
        const own = Math.max(chain.indexOf(layers[importerLayer]), 0);
        const parent = chain[own + 1];
        if (!parent) {
          this.error(`"${source}" imported from ${importerFile}, but theme "${chain[own].name}" has no parent with Astro sources.`);
        }
        const target = join(parent.srcDir, source.slice("@parent".length));
        return this.resolve(target, importer, { ...options, skipSelf: true });
      }

      // Only files of less specific layers are redirected; the project's
      // own imports and query-suffixed sub-requests (styles/scripts of one
      // .astro) stay put.
      if (importerLayer <= 0 || source.includes("?")) return null;
      const resolved = await this.resolve(source, importer, { ...options, skipSelf: true });
      if (!resolved || resolved.external) return resolved;
      const file = stripQuery(resolved.id);
      const targetLayer = layerOf(layers, file);
      if (targetLayer < 0) return resolved;
      const rel = relative(layers[targetLayer].srcDir, file);
      for (let i = 0; i < importerLayer; i++) {
        const candidate = join(layers[i].srcDir, rel);
        if (existsSync(candidate)) return candidate;
      }
      return resolved;
    },
  };
}

const SLOTS_ID = `${PKG_NAME}:slots`;
const RESOLVED_SLOTS_ID = `\0${SLOTS_ID}`;

/**
 * Slots: extension points several layers fill at once. Every
 * `src/slots/<slot>/<Name>.astro` of every layer is a contribution;
 * `fse-ssr/Slot.astro` (`<Slot name="sidebar-links" />`) renders them in
 * order — parent themes first, then modules, the project last. A more
 * specific layer's file of the same name replaces the other's.
 */
function collectSlots(layers) {
  const slots = new Map();
  for (const layer of [...layers].reverse()) {
    const dir = join(layer.srcDir, "slots");
    if (!existsSync(dir)) continue;
    for (const slot of readdirSync(dir, { withFileTypes: true })) {
      if (!slot.isDirectory()) continue;
      const files = readdirSync(join(dir, slot.name))
        .filter((f) => f.endsWith(".astro"))
        .sort();
      if (!slots.has(slot.name)) slots.set(slot.name, new Map());
      for (const file of files) {
        slots.get(slot.name).set(file, join(dir, slot.name, file));
      }
    }
  }
  return slots;
}

function slotsPlugin(layers) {
  return {
    name: SLOTS_ID,
    resolveId(id) {
      return id === SLOTS_ID ? RESOLVED_SLOTS_ID : null;
    },
    load(id) {
      if (id !== RESOLVED_SLOTS_ID) return null;
      const imports = [];
      const entries = [];
      let i = 0;
      for (const [slot, files] of collectSlots(layers)) {
        const names = [];
        for (const file of files.values()) {
          imports.push(`import S${i} from ${JSON.stringify(file)};`);
          names.push(`S${i}`);
          i++;
        }
        entries.push(`${JSON.stringify(slot)}: [${names.join(", ")}]`);
      }
      return `${imports.join("\n")}\nexport default { ${entries.join(", ")} };\n`;
    },
  };
}

/**
 * Tailwind only scans the project folder; module sources live elsewhere.
 * Adds an `@source` for each to the stylesheet that loads Tailwind — when
 * the file is *loaded*, because Tailwind's own plugin compiles it in the
 * first `transform` and may come before this one.
 */
function moduleSourcesPlugin(modules) {
  const sources = modules.filter((m) => m.srcDir).map((m) => m.srcDir);
  return {
    name: `${PKG_NAME}:module-sources`,
    enforce: "pre",
    load(id) {
      if (!sources.length || id.includes("?") || !id.endsWith(".css")) return null;
      let code;
      try {
        code = readFileSync(id, "utf8");
      } catch {
        return null;
      }
      if (!/@import\s+["']tailwindcss["']/.test(code)) return null;
      const lines = sources.map((dir) => `@source ${JSON.stringify(dir)};`).join("\n");
      return { code: `${code}\n/* ${PKG_NAME}: the app's modules */\n${lines}\n`, map: null };
    },
  };
}

const MIME = {
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".gif": "image/gif",
  ".webp": "image/webp",
  ".ico": "image/x-icon",
  ".css": "text/css",
  ".js": "text/javascript",
  ".json": "application/json",
  ".woff2": "font/woff2",
  ".txt": "text/plain",
};

/**
 * A module's `public/` is served at `/modules/<name>/` — by the dev server
 * here, and copied into the build output for the framework.
 */
function moduleAssetsPlugin(modules) {
  return {
    name: `${PKG_NAME}:module-assets`,
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const match = /^\/modules\/([^/]+)\/(.+)$/.exec((req.url ?? "").split("?")[0]);
        const module = match && modules.find((m) => m.name === match[1] && m.publicDir);
        if (!module) return next();
        const file = resolve(module.publicDir, decodeURIComponent(match[2]));
        if (!file.startsWith(module.publicDir + sep) || !existsSync(file)) return next();
        const ext = file.slice(file.lastIndexOf("."));
        res.setHeader("Content-Type", MIME[ext] ?? "application/octet-stream");
        res.end(readFileSync(file));
      });
    },
  };
}

function copyDir(from, to) {
  mkdirSync(to, { recursive: true });
  for (const entry of readdirSync(from, { withFileTypes: true })) {
    const src = join(from, entry.name);
    const dest = join(to, entry.name);
    if (entry.isDirectory()) copyDir(src, dest);
    else copyFileSync(src, dest);
  }
}

/** Every `.html` file under `dir`. */
function walkHtml(dir) {
  const out = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) out.push(...walkHtml(path));
    else if (entry.name.endsWith(".html")) out.push(path);
  }
  return out;
}

/** All page files under `dir`, as root-relative paths ("fse/list.astro"). */
function walkPages(dir, prefix = "") {
  const out = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) {
      out.push(...walkPages(join(dir, entry.name), rel));
    } else if (/\.(astro|md|mdx|html)$/.test(entry.name)) {
      out.push(rel);
    }
  }
  return out;
}

/** "foo/index.astro" → "/foo", "fse/list.astro" → "/fse/list". */
function routePattern(relPath) {
  let route = relPath.replace(/\.[^.]+$/, "");
  if (route === "index") return "/";
  route = route.replace(/\/index$/, "");
  return `/${route}`;
}

/**
 * One pages layer: injects every page under `pagesDir` whose route the
 * project doesn't define and no higher-priority layer has claimed yet.
 * Overriding = creating a same-path file under `src/pages/` (or in a more
 * specific theme).
 */
function injectPagesLayer(pagesDir, appPagesDir, claimed, injectRoute) {
  if (!existsSync(pagesDir)) return;
  for (const rel of walkPages(pagesDir)) {
    const pattern = routePattern(rel);
    if (claimed.has(pattern)) continue;
    claimed.add(pattern);
    const overridden = ["astro", "md", "mdx", "html"].some((ext) =>
      existsSync(join(appPagesDir, rel.replace(/\.[^.]+$/, `.${ext}`))),
    );
    if (overridden) continue;
    injectRoute({
      pattern,
      entrypoint: join(pagesDir, rel),
    });
  }
}

/**
 * The app's modules, in priority order, from `<modulesDir>/modules.json`
 * (written by `fse sync` / `fse module add`). A local module's entry points
 * at its own folder, a published one's at the copy `fse sync` made; paths
 * are relative to the index. Each module's `theme/` holds `src/` (pages,
 * components, slots) and `public/`.
 */
function readModules(modulesDir) {
  const index = join(modulesDir, "modules.json");
  if (!existsSync(index)) return [];
  let parsed;
  try {
    parsed = JSON.parse(readFileSync(index, "utf8"));
  } catch (err) {
    throw new Error(`${PKG_NAME}: invalid ${index}: ${err.message}`);
  }
  return (parsed.modules ?? []).map((m) => {
    const themeDir = m.theme ? realDir(resolve(modulesDir, m.theme)) : null;
    const sub = (name) =>
      themeDir && existsSync(join(themeDir, name)) ? realDir(join(themeDir, name)) : null;
    return {
      name: m.name,
      dir: themeDir,
      srcDir: sub("src"),
      publicDir: sub("public"),
      localesDir: m.locales ? resolve(modulesDir, m.locales) : null,
    };
  });
}

/**
 * The app root, relative to the theme project: the nearest of `..` (a
 * `theme/` folder) and `../..` (a `themes/<name>/` folder) that holds the
 * app's `fse.toml` or `Cargo.toml`; `..` when neither does.
 */
function appRootOf(rootDir) {
  for (const rel of ["..", "../.."]) {
    const dir = resolve(rootDir, rel);
    if (existsSync(join(dir, "fse.toml")) || existsSync(join(dir, "Cargo.toml"))) return rel;
  }
  return "..";
}

/**
 * @param {{ locales?: string, defaultLocale?: string, modulesDir?: string, inheritPages?: boolean }} [options]
 *   `locales`: path to the locale directory, relative to the project root
 *   (default: the app's `locales/` — `../locales` for a `theme/` folder,
 *   `../../locales` for a `themes/<name>/` folder, whichever holds the app).
 *   `modulesDir`: where `fse sync` writes the modules index (default: the
 *   app's `.fse/modules`, found the same way). Module sources layer between
 *   the project and its parent themes.
 *   `inheritPages`: build the ancestors' pages into this theme with its
 *   overrides applied (default true). With `false` the build only contains
 *   the project's own pages and the framework serves everything else from
 *   the parent's built templates.
 *
 * The theme chain comes from the project's `theme.json`
 * (`{ "name": "my-theme", "parent": "fse-theme-default" }`); the manifest is
 * copied into the build output, which is what the framework loads.
 */
export default function fseSsr(options = {}) {
  const { defaultLocale = "en", inheritPages = true } = options;
  let rootDir;
  let modules = [];
  return {
    name: PKG_NAME,
    hooks: {
      "astro:config:setup": ({ config, updateConfig, injectRoute, addMiddleware, logger }) => {
        rootDir = fileURLToPath(config.root);
        // Every rendered page passes through it, so the page's own `{{`, `{%`
        // and `{#` become text and fse-ssr's tags become Tera (see src/tera.ts).
        addMiddleware({
          entrypoint: fileURLToPath(new URL("./dist/middleware.js", import.meta.url)),
          order: "pre",
        });
        const appRoot = appRootOf(rootDir);
        const locales = options.locales ?? `${appRoot}/locales`;
        const modulesDir = resolve(rootDir, options.modulesDir ?? `${appRoot}/.fse/modules`);
        modules = readModules(modulesDir);
        generateTranslationTypes(
          config.root,
          locales,
          defaultLocale,
          logger,
          modules.map((m) => m.localesDir).filter(Boolean),
        );
        const chain = resolveThemeChain(rootDir, logger);
        if (chain.length > 1) {
          logger.info(`Theme chain: ${chain.map((l) => l.name).join(" -> ")}`);
        }
        if (modules.length) {
          logger.info(`Modules: ${modules.map((m) => m.name).join(", ")}`);
        }
        const layers = sourceLayers(chain, modules);
        updateConfig({
          vite: {
            plugins: [
              themeResolverPlugin(chain, layers),
              slotsPlugin(layers),
              moduleSourcesPlugin(modules),
              moduleAssetsPlugin(modules),
              vitePlugin(),
            ],
            resolve: {
              // Pin this package's own entries to absolute paths so imports
              // resolve from *anywhere* — parent theme/module sources
              // typically live outside the project tree (symlinked packages,
              // extracted module frontends) where node_modules lookup fails.
              alias: {
                [`${PKG_NAME}/ssr`]: fileURLToPath(
                  new URL("./dist/runtime.js", import.meta.url),
                ),
                [`${PKG_NAME}/client`]: fileURLToPath(
                  new URL("./dist/client.js", import.meta.url),
                ),
                [`${PKG_NAME}/Slot.astro`]: fileURLToPath(
                  new URL("./Slot.astro", import.meta.url),
                ),
              },
            },
            // The dev server may serve files of parent themes that live
            // outside the project (e.g. a linked package).
            server: {
              fs: {
                allow: [rootDir, ...chain.map((l) => l.dir), ...modules.map((m) => m.dir).filter(Boolean)],
              },
            },
          },
        });
        // Page priority: project (file-based routing) > modules > parent >
        // grandparent.
        const appPagesDir = fileURLToPath(new URL("./pages", config.srcDir));
        const claimed = new Set();
        for (const module of modules.filter((m) => m.srcDir)) {
          injectPagesLayer(join(module.srcDir, "pages"), appPagesDir, claimed, injectRoute);
        }
        if (inheritPages) {
          for (const layer of chain.slice(1)) {
            injectPagesLayer(join(layer.srcDir, "pages"), appPagesDir, claimed, injectRoute);
          }
        }
      },
      "astro:build:done": ({ dir, logger }) => {
        // A page that skipped the middleware would still hold fse-ssr's
        // placeholders instead of Tera tags: fail rather than ship it.
        const unfinished = walkHtml(fileURLToPath(dir)).filter((file) =>
          /[\uFDD0-\uFDD9]/.test(readFileSync(file, "utf8")),
        );
        if (unfinished.length) {
          throw new Error(
            `${PKG_NAME}: ${unfinished.map((f) => relative(fileURLToPath(dir), f)).join(", ")} ` +
              "did not pass through the fse-ssr middleware (its Tera tags are unfinished).",
          );
        }
        for (const module of modules.filter((m) => m.publicDir)) {
          copyDir(module.publicDir, join(fileURLToPath(dir), "modules", module.name));
        }
        const manifest = join(rootDir, "theme.json");
        if (existsSync(manifest)) {
          // The built manifest also names the modules built in, so the
          // framework can refuse to boot with a theme built before a module
          // was added.
          const built = JSON.parse(readFileSync(manifest, "utf8"));
          const withSources = modules.filter((m) => m.dir).map((m) => m.name);
          if (withSources.length) built.modules = withSources;
          else delete built.modules;
          writeFileSync(join(fileURLToPath(dir), "theme.json"), `${JSON.stringify(built, null, 2)}\n`);
        } else {
          logger.warn(
            "No theme.json in the project root — the framework can't load this build as a theme.",
          );
        }
      },
    },
  };
}
