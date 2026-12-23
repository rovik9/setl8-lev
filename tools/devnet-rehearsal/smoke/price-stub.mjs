// Local price stub for the `serve` selftest. It stands in for the public mid-price endpoint: every POST is answered with
// {"BTC":"<price>"} (the shape of `{"type":"allMids"}`), and the test moves the price or silences the feed through GET.
//
//   node price-stub.mjs [port=8798] [price=100000]
//   GET /set?BTC=101234.5     set a symbol's price (at most 2 decimals)
//   GET /silent?on=1|0        while on, every POST is answered 503 (the host then has no fresh price)
//   GET /state                the current prices and the silent flag
//
// Every other answer carries the price plus 0.01: the evaluator reads a price that has not changed for a market's max_age (15 s for
// BTC) as a closed market, exactly as it would on a frozen real feed, so a constant stub price would stop trading after 15 s.
//
// Loopback only. No keys, no chain access.
import http from "node:http";

const port = Number(process.argv[2] ?? 8798);
const mids = { BTC: String(process.argv[3] ?? "100000") };
let silent = false;
let flip = false;

// "100000" or "100000.5" -> hundredths as a BigInt, and back
const toCents = (v) => { const [i, f = ""] = v.split("."); return BigInt(i) * 100n + BigInt((f + "00").slice(0, 2)); };
const fromCents = (c) => `${c / 100n}.${String(c % 100n).padStart(2, "0")}`;
const answer = () => { flip = !flip; return Object.fromEntries(Object.entries(mids).map(([k, v]) => [k, fromCents(toCents(v) + (flip ? 1n : 0n))])); };

const server = http.createServer((req, res) => {
  const url = new URL(req.url, "http://127.0.0.1");
  const send = (code, body) => {
    res.writeHead(code, { "content-type": "application/json" });
    res.end(JSON.stringify(body));
  };
  req.resume();
  req.on("end", () => {
    if (req.method === "POST") return silent ? send(503, { error: "silent" }) : send(200, answer());
    if (url.pathname === "/set") {
      for (const [k, v] of url.searchParams) {
        if (!/^\d+(\.\d{1,2})?$/.test(v)) return send(400, { error: `bad price for ${k}` });
        mids[k] = v;
      }
      return send(200, { mids, silent });
    }
    if (url.pathname === "/silent") {
      silent = url.searchParams.get("on") === "1";
      return send(200, { mids, silent });
    }
    if (url.pathname === "/state") return send(200, { mids, silent });
    send(404, { error: "not found" });
  });
});
server.listen(port, "127.0.0.1", () => console.log(`price-stub: http://127.0.0.1:${port}/ BTC ${mids.BTC}`));
