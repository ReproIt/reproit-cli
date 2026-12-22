// A Vercel Function with the `(req, res)` signature and the helpers of the Node.js runtime.
import pg from 'pg';
import { instrumentPg, withVercel } from '@reproit/node/serverless';

instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
export const close = () => pool.end();

export default withVercel(async (req, res) => {
  const { rows } = await pool.query('SELECT price_cents FROM orders WHERE id = $1', [req.body.id]);
  try {
    res.status(200).json({ cents: rows[0].price_cents.toFixed(0), mode: req.query.mode });
  } catch (err) {
    res.status(500).json({ error: err.message, mode: req.query.mode });
  }
}, { cooldownSecs: 0 });
