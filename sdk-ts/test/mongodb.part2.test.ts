// Part 2 of mongodb.ts, which runs in parts at the same time (part.ts).
import { pickPart } from "./part.ts";

pickPart(2);
await import("./mongodb.ts");
