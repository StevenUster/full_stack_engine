// Regression fixture for fse-ssr's compiler: every page under src/pages
// exercises one construct; `bun test` in fse-ssr builds it and checks the
// emitted Tera (test/compile.test.ts). `errors/*.astro` are pages that must
// fail the build — the test builds each one on its own (FSE_CASE_SRC).
import { defineConfig } from "astro/config";
import fseSsr from "fse-ssr";

export default defineConfig({
  srcDir: process.env.FSE_CASE_SRC ?? "./src",
  outDir: process.env.FSE_CASE_OUT ?? "./dist",
  integrations: [fseSsr({ locales: "./locales", defaultLocale: "en", modulesDir: "./.fse/modules" })],
});
