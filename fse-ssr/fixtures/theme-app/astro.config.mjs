// Fixture child theme for the theme-inheritance build: theme.json names
// fse-theme-default as parent. Expected in dist/ after `bun run build`:
// - every parent page (inherited), its sidebar holding both slot
//   contributions (MODULE-BLOG-LINK, then FIXTURE-SIDEBAR-LINK),
// - this theme's own override of fse/public-detail (APP-OVERRIDE-DETAIL),
// - the module page (MODULE-BLOG-PAGE) rendered in the theme's layout, its
//   module-only class (tracking-[0.42em]) in the CSS,
// - the module's public file at modules/blog/blog.txt,
// - theme.json copied from the project root, naming the module.
import tailwindcss from "@tailwindcss/vite";
import { defineConfig } from "astro/config";
import fseSsr from "fse-ssr";

export default defineConfig({
  integrations: [
    fseSsr({
      locales: "./locales",
      defaultLocale: "en",
      modulesDir: "./.fse/modules",
    }),
  ],
  vite: {
    plugins: [tailwindcss()],
  },
});
