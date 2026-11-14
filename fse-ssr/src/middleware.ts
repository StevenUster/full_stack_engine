/**
 * Astro middleware the fse-ssr integration installs: turns every rendered
 * page into its finished Tera template (see `./tera.ts`) — in `astro dev`,
 * whose pages the framework loads in development, and in `astro build`,
 * whose output it embeds.
 */
import { finalizeTemplate } from "./tera.js";

export async function onRequest(
  _context: unknown,
  next: () => Promise<Response>,
): Promise<Response> {
  const response = await next();
  if (!(response.headers.get("content-type") ?? "").includes("text/html")) {
    return response;
  }
  const headers = new Headers(response.headers);
  headers.delete("content-length");
  return new Response(finalizeTemplate(await response.text()), {
    status: response.status,
    statusText: response.statusText,
    headers,
  });
}
