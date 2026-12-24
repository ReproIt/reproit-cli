// An app that sends a `Date` parameter before it fails on a null coupon.
import express from 'express';
import pg from 'pg';
import { expressErrors, expressMiddleware, tagSql } from '@reproit/node';

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const app = express();
app.use(expressMiddleware());
app.get('/audit', async (_req, res) => {
  const { rows: [{ coupon }] } = await pool.query(
    tagSql('INSERT INTO audits (at) VALUES ($1) RETURNING coupon'), [new Date()]);
  res.json({ coupon: coupon.trim() });
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
