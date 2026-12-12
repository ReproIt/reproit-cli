// Part 1 of seeded.ts, which runs in parts at the same time (part.ts).
import { pickPart } from "./part.ts";

pickPart(1);
await import("./seeded.ts");
