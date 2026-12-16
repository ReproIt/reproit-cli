// A minimal Express service wired for Repro It. Without REPROIT_CONTROL the shim does nothing.
import express from 'express';
import pg from 'pg';
import { assert, expressErrors, expressMiddleware, instrumentPg } from '@reproit/node';

instrumentPg(pg); // tags each query with the op that made it, so replay can answer it
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 4 });

const app = express();
app.use(expressMiddleware()); // records each request as one op and hooks outbound HTTP

app.get('/orders/:id', async (req, res) => {
  const { rows } = await pool.query('SELECT id, total_cents FROM orders WHERE id = $1', [
    req.params.id,
  ]);
  if (rows.length === 0) return res.status(404).json({ error: 'not found' });
  // assert never throws: production keeps its answer, and Repro It keeps the capture.
  assert(rows[0].total_cents >= 0, `order ${req.params.id} has a negative total`);
  const tax = await fetch(`${process.env.TAX_URL}/rates`).then((r) => r.json());
  res.json({ id: rows[0].id, total_cents: rows[0].total_cents, rate: tax.rate });
});

app.use(expressErrors()); // records an error the routes did not catch, then Express answers 500
app.listen(Number(process.env.PORT), '127.0.0.1');
