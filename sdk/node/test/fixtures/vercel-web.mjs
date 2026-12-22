// A Vercel Function with the Web signature.
import { withVercel } from '@reproit/node/serverless';

export const POST = withVercel(async (request) => {
  const { id } = await request.json();
  const { rate } = await (await fetch(`${process.env.RATES_URL}/rates`)).json();
  const prices = { 8: 4900 };
  return Response.json({ cents: (prices[id].toFixed(0)) * rate });
}, { cooldownSecs: 0 });
