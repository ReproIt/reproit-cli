// Part 3 of seeded.ts, which runs in parts at the same time (part.ts).
import { pickPart } from "./part.ts";

pickPart(3);
await import("./seeded.ts");
