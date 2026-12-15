// A stand-in for the Stripe invoice items API on 127.0.0.1:<port>. No network, no real keys.
// It accepts any `sk_test_` key and gives each new invoice item the next `ii_` id.
import http from 'node:http';

let next = 1;
http.createServer((req, res) => {
  let body = '';
  req.on('data', (chunk) => { body += chunk; });
  req.on('end', () => {
    const auth = req.headers.authorization ?? '';
    const ok = req.method === 'POST' && req.url === '/v1/invoiceitems' && auth.startsWith('Bearer ');
    const form = Object.fromEntries(new URLSearchParams(body));
    const reply = ok
      ? { id: `ii_demo${String(next++).padStart(4, '0')}`, object: 'invoiceitem', ...form,
          amount: Number(form.amount) }
      : { error: { type: 'invalid_request_error' } };
    res.writeHead(ok ? 200 : 400, { 'content-type': 'application/json' });
    res.end(JSON.stringify(reply));
  });
}).listen(Number(process.argv[2]), '127.0.0.1');
