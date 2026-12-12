// Part 3 of crash-pending.ts, which runs in parts at the same time (part.ts).
import { pickPart } from "./part.ts";

pickPart(3);
await import("./crash-pending.ts");
