import { als } from './context.ts';
import { caught } from './core.ts';

/** What the middleware needs from a Hono context. `hono` is not a dependency. */
interface HonoContext {
  error?: unknown;
}

/**
 * Hono middleware: `app.use(honoErrors())`, before the routes. Hono turns an error into a response
 * itself, so `withReproit` sees only the status. This keeps the error for the capture. It changes
 * no response.
 */
export function honoErrors(): (c: HonoContext, next: () => Promise<void>) => Promise<void> {
  return async (c, next) => {
    await next(); // Hono sets `c.error` and does not throw here.
    const ctx = als.getStore();
    if (ctx && c.error !== undefined) caught.set(ctx, c.error);
  };
}
