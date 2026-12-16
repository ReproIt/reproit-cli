import type { FastifyPluginCallback } from 'fastify';
import { begin, caught, collectBody, finish, install, nodeHeaders, nodeStart, tapResponse } from './core.ts';
import { als, type OpCtx } from './context.ts';

const ops = new WeakMap<object, OpCtx>();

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
      ops.set(raw, b.ctx);
      if (b.ctx.resp) tapResponse(b.ctx, reply.raw);
      als.run(b.ctx, () => next(null, payload));
    };
    go().catch(() => next(null, payload));
  });
  app.addHook('onError', (request, _reply, error, next) => {
    caught.set(request.raw, error);
    next();
  });
  app.addHook('onResponse', (request, reply, next) => {
    const ctx = ops.get(request.raw);
    if (ctx) finish(ctx, reply.statusCode, caught.get(request.raw), nodeHeaders(reply.raw));
    next();
  });
  done();
};
// Without this symbol Fastify scopes the hooks to the plugin and misses the app's own routes.
(fastifyPlugin as unknown as Record<symbol, boolean>)[Symbol.for('skip-override')] = true;
