// The shape of Outline: Koa 3, CommonJS modules, @koa/bodyparser, Sequelize on `pg`, a sub-app
// error middleware that throws a replacement, and its own `ctx.onerror`.
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const Koa = require('koa');
const { bodyParser } = require('@koa/bodyparser');
const pg = require('pg');
const Redis = require('ioredis');
const { Sequelize, DataTypes } = require('sequelize');
const { instrumentPg, instrumentRedis, koaMiddleware } = require('@reproit/node');

instrumentPg(pg);
instrumentRedis(Redis);
const sequelize = new Sequelize(process.env.DATABASE_URL, { logging: false });
const Document = sequelize.define('document', {
  id: { type: DataTypes.UUID, primaryKey: true, defaultValue: () => require('node:crypto').randomUUID() },
  title: DataTypes.TEXT,
  note: DataTypes.TEXT,
});
const redis = new Redis(process.env.REDIS_URL);
await sequelize.authenticate(); // as Outline does at boot

const app = new Koa();
app.context.onerror = function (err) {
  if (err === null || err === undefined) return;
  this.status = err.status || 500;
  this.res.end(JSON.stringify({ ok: false }));
};
app.use(koaMiddleware());
app.use(bodyParser());
app.use(async (ctx) => {
  const { title } = ctx.request.body;
  const limit = await redis.get('limit');
  const found = await sequelize.transaction(async (transaction) => {
    await Document.create({ title }, { transaction });
    return Document.findOne({ where: { title }, transaction });
  });
  ctx.body = { id: found.id, slug: found.note.toLowerCase(), limit, at: Date.now() };
});
app.listen(process.env.PORT || 3000);
