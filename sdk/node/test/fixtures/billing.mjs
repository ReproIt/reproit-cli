// The app of the export test. Its two bugs depend on recorded data: a total over 64 bits, and an
// enum value that the code does not know.
import express from 'express';
import pg from 'pg';
import { expressErrors, expressMiddleware } from '@reproit/node';

const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
const app = express();
app.use(expressMiddleware());
app.use(express.json());

const FIND = `SELECT id, public_id, email, full_name, kind, total, balance, profile, deleted_at
  FROM customers WHERE email = $1 AND note = 'call Quilla Vexworth'`;

app.post('/customers/:id/invoice', async (req, res) => {
  if (!req.headers.authorization?.startsWith('Bearer ')) return res.status(401).end();
  const { rows } = await pool.query(FIND, [req.body.email]);
  const row = rows[0];
  // The app compares two values of the capture, so equal values must stay equal.
  if (row.email !== req.body.email || row.public_id !== req.params.id) return res.status(404).end();
  if (row.deleted_at !== null || typeof row.id !== 'number') return res.status(410).end();
  const sent = await fetch(`${process.env.CRM_URL}/contacts/${row.public_id}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', authorization: 'Bearer crm-Q7xZ81kLmN20pq' },
    body: JSON.stringify({ email: row.email, name: row.full_name, source: 'billing' }),
  });
  const contact = await sent.json();
  if (contact.email !== row.email) return res.status(409).end();
  if (BigInt(row.total) > 9223372036854775807n) throw new RangeError('total does not fit in 64 bits');
  if (row.kind === 'PERCENT') throw new TypeError('no rule for this discount');
  return res.json({ ok: true, name: row.full_name });
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
