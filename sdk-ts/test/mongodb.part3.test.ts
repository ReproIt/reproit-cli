// Part 3 of mongodb.ts, which runs in parts at the same time (part.ts).
import { pickPart } from "./part.ts";

pickPart(3);
await import("./mongodb.ts");
