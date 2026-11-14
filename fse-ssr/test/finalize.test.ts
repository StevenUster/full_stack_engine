// Unit tests for the step that turns a rendered page into its Tera template.
import { describe, expect, test } from "bun:test";

import {
  LOOP_INDEX,
  LOOP_INDEX_SET,
  LOOP_VAR,
  TOKEN_END,
  blockTag,
  exprTag,
  finalizeTemplate,
  liveTera,
} from "../src/tera";

const loopVar = (n: number) => `${LOOP_VAR}${n}${TOKEN_END}`;
const loopIndex = (n: number) => `${LOOP_INDEX}${n}${TOKEN_END}`;
const indexSet = (n: number) => `${LOOP_INDEX_SET}${n}${TOKEN_END}`;

describe("finalizeTemplate", () => {
  test("fse-ssr's own tags become Tera", () => {
    expect(finalizeTemplate(`<p>${exprTag("row.title")}</p>${blockTag("if x")}y${blockTag("endif")}`)).toBe(
      "<p>{{ row.title }}</p>{% if x %}y{% endif %}",
    );
  });

  test("every other {{, {% and {# of the page is text", () => {
    expect(finalizeTemplate("{{ donor }} {% if %} {#e=0 #}")).toBe(
      '{{ "{{" }} donor }} {{ "{%" }} if %} {{ "{#" }}e=0 #}',
    );
    expect(finalizeTemplate("{{{x")).toBe('{{ "{{" }}{x');
    // A lone `{` right before a tag would read as `{{{`.
    expect(finalizeTemplate(`{${exprTag("a")}`)).toBe('{{ "{" }}{{ a }}');
    expect(finalizeTemplate("a { b } {}")).toBe("a { b } {}");
  });

  test("a page without braces or placeholders is returned as is", () => {
    const page = "<p>plain</p>";
    expect(finalizeTemplate(page)).toBe(page);
  });

  test("text {% raw %} blocks stay as they are", () => {
    const page = "{% raw %}<code>{{ x }}</code>{% endraw %} {{ y }}";
    expect(finalizeTemplate(page)).toBe('{% raw %}<code>{{ x }}</code>{% endraw %} {{ "{{" }} y }}');
    expect(finalizeTemplate("{%- raw -%}{# c #}{%- endraw -%}")).toBe("{%- raw -%}{# c #}{%- endraw -%}");
  });

  test("set:html Tera is live, raw blocks included", () => {
    const page = liveTera("{% raw %}") + "<code>{{ s }}</code>" + liveTera("{% endraw %}") + liveTera("{{ rows | safe }}");
    expect(finalizeTemplate(page)).toBe("{% raw %}<code>{{ s }}</code>{% endraw %}{{ rows | safe }}");
    expect(liveTera("{{ a }} {% b %} {# c #} {{ open")).toBe(
      `${exprTag("a")} ${blockTag("b")} \uFDD4 c \uFDD5 {{ open`,
    );
  });

  test("tag source escaped by Astro is unescaped", () => {
    expect(finalizeTemplate(exprTag("t.x | default(value=&#39;a &amp; b&#39;)"))).toBe(
      "{{ t.x | default(value='a & b') }}",
    );
  });

  test("loop variables are numbered per page, in document order", () => {
    const page =
      blockTag(`for ${loopVar(41)} in rows`) +
      indexSet(41) +
      blockTag(`for ${loopVar(7)} in ${loopVar(41)}.tags`) +
      indexSet(7) +
      exprTag(`${loopIndex(41)} + 1`) +
      exprTag(`${loopVar(7)}.name`) +
      blockTag("endfor") +
      blockTag("endfor");
    expect(finalizeTemplate(page)).toBe(
      "{% for it0 in rows %}{% set ix0 = loop.index0 %}" +
        "{% for it1 in it0.tags %}{{ ix0 + 1 }}{{ it1.name }}{% endfor %}{% endfor %}",
    );
  });
});
