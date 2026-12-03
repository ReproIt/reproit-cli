// The app of stamp.test.ts. It sends a fixed millisecond time that passes
// the Luhn check to an upstream, as a JSON number and as text, and answers
// with it. The card rule masks both forms. `?fail=1` also fails an
// assertion. `later` sends the next time that passes the Luhn check, and
// `fixed` removes the failure.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";

const STAMP = process.argv.includes("later") ? 1796315793721 : 1796315793713;
const fixed = process.argv.includes("fixed");

const app = express();
app.use(reproit.express());
app.get("/stamp", async (req, res) => {
  const stamp = { at: STAMP, text: String(STAMP) };
  await fetch(`${process.env.STAMP_UPSTREAM}/log`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(stamp),
  });
  if (req.query.fail && !fixed) reproit.fail("stamp invariant");
  res.json(stamp);
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
