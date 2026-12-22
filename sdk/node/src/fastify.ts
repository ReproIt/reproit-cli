import type { FastifyPluginCallback } from 'fastify';
import { beforeResponseEnds, begin, caught, collectBody, finish, install, nodeHeaders, nodeStart, tapResponse } from './core.ts';
import { als } from './context.ts';

/** Fastify plugin: `app.register(reproitFastify)`. It applies to every route. */
export const fastifyPlugin: FastifyPluginCallback = (app, _opts, done) => {
  if (!install()) return done();
  app.addHook('preParsing', (request, reply, payload, next) => {
    const raw = request.raw;
    const go = async (): Promise<void> => {
      const body = payload === raw ? await collectBody(raw) : null;
      const b = body ? await begin(nodeStart(raw, body)) : null;
      if (b?.kind === 'fail') return next(new Error('reproit: replay ticks unavailable'));
      if (b?.kind !== 'run') return next(null, payload);
      const { ctx } = b;
      const res = reply.raw;
      beforeResponseEnds(res, () => finish(ctx, res.statusCode, caught.get(raw), nodeHeaders(res)));
      if (ctx.resp) tapResponse(ctx, res); // Outside the call above, so it has the last chunk first.
      als.run(ctx, () => next(null, payload));
    };
    go().catch(() => next(null, payload));
  });
  app.addHook('onError', (request, _reply, error, next) => {
    caught.set(request.raw, error);
    next();
  });
  done();
};
// Without this symbol Fastify scopes the hooks to the plugin and misses the app's own routes.
(fastifyPlugin as unknown as Record<symbol, boolean>)[Symbol.for('skip-override')] = true;
