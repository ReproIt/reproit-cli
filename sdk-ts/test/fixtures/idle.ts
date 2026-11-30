// An idle app for the shutdown test. With the argument `handler` it has its
// own SIGTERM listener, which exits with code 7.
import "../../src/register.ts";

if (process.argv[2] === "handler") {
  process.on("SIGTERM", () => {
    console.log("app handler");
    process.exit(7);
  });
}
setInterval(() => undefined, 1_000);
console.log("ready");
