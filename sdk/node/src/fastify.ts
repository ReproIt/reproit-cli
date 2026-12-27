import type { FastifyPluginCallback } from 'fastify';
import { begin, caught, collectBody, endWithResponse, install, NO_REPLAY, nodeStart } from './core.ts';
import { als } from './context.ts';

/** Fastify plugin: `await app.register(fastifyPlugin)`. It applies to every route. `onRequest`
 *  hooks that are added before it run outside the operation. */
export const fastifyPlugin: FastifyPluginCallback = (app, _opts, done) => {
  if (!install()) return done();
  // `onRequest` is the first hook. Middleware adapters such as NestJS's run there, and their calls
  // must belong to the operation.
  app.addHook('onRequest', (request, reply, next) => {
    const raw = request.raw;
    const go = async (): Promise<void> => {
      const b = await begin(nodeStart(raw, await collectBody(raw)));
      if (b.kind === 'fail') return next(new Error(NO_REPLAY));
      if (b.kind !== 'run') return next();
      const { ctx } = b;
      endWithResponse(ctx, raw, reply.raw);
      als.run(ctx, () => next());
    };
    go().catch(() => next());
  });
  app.addHook('onError', (request, _reply, error, next) => {
    caught.set(request.raw, error);
    next();
  });
  done();
};
// Without this symbol Fastify scopes the hooks to the plugin and misses the app's own routes.
(fastifyPlugin as unknown as Record<symbol, boolean>)[Symbol.for('skip-override')] = true;
