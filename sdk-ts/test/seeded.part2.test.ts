// Part 2 of seeded.ts, which runs in parts at the same time (part.ts).
import { pickPart } from "./part.ts";

pickPart(2);
await import("./seeded.ts");
