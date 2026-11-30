// Load for the record-mode overhead benchmark: a logged-in user reads and
// updates todos with a fixed concurrency. Prints the latency percentiles in
// milliseconds as JSON.
//
//   node bench.mjs BASE_URL REQUESTS CONCURRENCY
const [base, total = "4000", concurrency = "8"] = process.argv.slice(2);
const requests = Number(total);
const workers = Number(concurrency);

async function call(method, path, token, body) {
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  const response = await fetch(`${base}${path}`, { method, headers, body: body && JSON.stringify(body) });
  await response.arrayBuffer();
  return response;
}

const email = `bench-${process.pid}-${Date.now()}@example.test`;
await call("POST", "/register", null, { email, password: "bench-password-1" });
const login = await call("POST", "/login", null, { email, password: "bench-password-1" });
const { token } = await (await fetch(`${base}/login`, {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({ email, password: "bench-password-1" }),
})).json();
void login;
const ids = [];
for (let i = 0; i < 20; i += 1) {
  const response = await fetch(`${base}/todos`, {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${token}` },
    body: JSON.stringify({ title: `todo ${i}` }),
  });
  ids.push((await response.json()).id);
}

const mix = [
  () => call("GET", "/todos", token),
  () => call("GET", "/stats", token),
  (i) => call("PATCH", `/todos/${ids[i % ids.length]}`, token, { done: i % 2 === 0 }),
];

async function run(count) {
  const latencies = [];
  let next = 0;
  async function worker() {
    for (;;) {
      const i = next;
      next += 1;
      if (i >= count) return;
      const started = process.hrtime.bigint();
      const response = await mix[i % mix.length](i);
      if (!response.ok) throw new Error(`request ${i} failed with ${response.status}`);
      latencies.push(Number(process.hrtime.bigint() - started) / 1e6);
    }
  }
  await Promise.all(Array.from({ length: workers }, worker));
  return latencies.sort((a, b) => a - b);
}

await run(Math.min(500, requests));
const latencies = await run(requests);
const at = (q) => latencies[Math.min(latencies.length - 1, Math.floor(q * latencies.length))];
console.log(JSON.stringify({ p50: at(0.5), p99: at(0.99), requests: latencies.length }));
