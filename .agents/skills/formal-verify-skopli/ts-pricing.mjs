import { readFileSync } from "node:fs";
import { costUsd } from "../../../src/pricing/index.ts";
import { candidateKeys, isZeroCost, matchModel } from "../../../src/pricing/match.ts";

const req = JSON.parse(readFileSync(0, "utf8"));

if (req.kind === "cost") {
  const f64 = new Float64Array(1);
  const u64 = new BigUint64Array(f64.buffer);
  const out = req.cases.map((c) => {
    const tokens = { ...c.tokens };
    if (typeof tokens.cacheWrite1h === "string") tokens.cacheWrite1h = Number(tokens.cacheWrite1h);
    const usd = costUsd(tokens, c.price);
    f64[0] = usd;
    return { usd, bits: u64[0].toString(16).padStart(16, "0") };
  });
  process.stdout.write(JSON.stringify(out));
} else if (req.kind === "candidates") {
  process.stdout.write(JSON.stringify(req.cases.map((m) => candidateKeys(m))));
} else if (req.kind === "zeroCost") {
  process.stdout.write(JSON.stringify(req.cases.map((p) => isZeroCost(p))));
} else if (req.kind === "match") {
  const out = req.cases.map((c) => {
    const map = new Map(c.entries);
    const res = matchModel(c.model, map, { skipZeroCost: c.skipZeroCost });
    if ("key" in res) {
      return { hit: true, key: res.key, price: res.price };
    }
    return { hit: false, attempted: res.attempted, zeroCostKey: res.zeroCostKey ?? null };
  });
  process.stdout.write(JSON.stringify(out));
} else {
  throw new Error(`unknown kind: ${String(req.kind)}`);
}
