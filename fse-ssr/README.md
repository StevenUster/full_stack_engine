# fse-ssr

Compile-to-Tera SSR bindings for [full_stack_engine](https://github.com/StevenUster/full_stack_engine)'s
Astro starter. Author `.astro` templates in native TypeScript against
`ssr<T>()` placeholders; a build-time Astro/Vite integration compiles the
expressions that touch them into the equivalent Tera syntax, so the built
HTML is exactly what the Rust backend's Tera renderer expects — no template
syntax ever appears in frontend source.

This package is not generically reusable outside apps built on
full_stack_engine: it assumes the framework's `render_tpl` context shape and
the `<script type="application/json" id="__fse-props__">` placeholder emitted
by its `Layout.astro`. See the starter's [README](../starter/README.md#server-rendered-data-in-templates-fse-ssr)
for usage and the supported expression grammar.

## Themes

The integration reads the project's `theme.json`. With a `parent`
(`{ "name": "my-theme", "parent": "fse-theme-default" }`), the parent's
pages are built into this project with the project's overrides of any
parent `src/` file applied, and `@parent/...` imports the parent's originals.
`theme.json` is copied into the build output, which is what the framework
loads. A parent is looked up first among the theme's sibling folders (the
other themes of an app's `themes/` folder, read live from disk), then as an
installed package. `@theme/...` imports the most specific layer's version
of a file. `fse-ssr/Slot.astro` renders a slot: every
`src/slots/<slot>/*.astro` of the theme chain and the app's modules.

The app's modules (`.fse/modules/modules.json`, written by `fse sync`) layer
between the project and its parents: their pages, components and slots
build into the project, their `public/` is served at `/modules/<name>/`,
their locales join the generated `t.*` types and their sources are added to
Tailwind's `@source`. See [docs/themes.md](../docs/themes.md).

## Entry points

- `fse-ssr` — the Astro integration (`astro.config.mjs`).
- `fse-ssr/ssr` — `ssr<T>()` and its types, for use inside `.astro` files.
- `fse-ssr/client` — `pageProps<T>()`, for browser/island code.

## Development

```bash
bun install
bun run build   # tsc, one-shot
bun run dev     # tsc --watch
bun run test    # tsc + bun test
```

While Astro renders, the runtime writes Tera delimiters as Unicode
noncharacters; the integration's middleware (`src/middleware.ts`, dev and
build) turns them into `{{ }}` / `{% %}` and every other `{{`, `{%`, `{#`
of the page into literal text (`src/tera.ts`). `set:html` strings are the
one place a page writes live Tera itself.

`bun run test` builds `fixtures/cases` (one page per construct: nested
loops, null/undefined comparisons, arithmetic, literal braces) and checks
the emitted Tera; with `cargo` on the PATH it also renders the templates
with Tera 1.20 (`test/tera-render`). Every page in `fixtures/cases/errors`
must fail the build with the message the test names.

This package is standalone — it isn't linked into the starter via a
workspace. To try local changes in the starter before publishing a new
version, `bun publish` a prerelease (or use `bun pm pack` + install the
tarball) and bump the starter's `fse-ssr` dependency to it.

## Publishing

```bash
bun run build
bun publish
```
