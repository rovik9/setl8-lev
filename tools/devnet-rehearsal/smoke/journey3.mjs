// Third local selftest of the live evaluator host (`serve`): the additions the browser apps use.
//
//   CORS (a preflight and a GET from an allowed origin and from a refused one); GET /candles (stub mode); GET /trades (empty, then one
//   closed trade whose numbers agree with the balance, the same list after a restart); POST /tx/send (relays a wallet-signed
//   open_account and request_advance, refuses another instruction and an unsigned transaction); GET /vault around a payout cycle.
//
// Prerequisites: `scripts/devnet-rehearsal.sh selftest start` and `selftest run --only S0,S1` on a FRESH local validator (the /settle
// here must be the vault's first payout cycle). The script starts and stops its own price stub and its own `serve` process.
//
//   node tools/devnet-rehearsal/smoke/journey3.mjs          (about 5 minutes)
//
// Environment: as journey2.mjs. Output: public data only. The trader keys are generated in memory and never printed.
import { spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO = path.resolve(HERE, "../../..");
const FRONT = process.env.SETL8_FRONT ?? path.join(os.homedir(), "Documents/setl8-front");
const RPC = process.env.JOURNEY_RPC ?? "http://127.0.0.1:8899";
const HOST_PORT = Number(process.env.JOURNEY_HOST_PORT ?? 8797);
const STUB_PORT = Number(process.env.JOURNEY_STUB_PORT ?? 8798);
const LIVE_DIR = path.join(process.env.SETL8_DEVNET_LEV_DIR ?? path.join(os.homedir(), ".setl8-devnet-lev"), "work-localnet/live");
const LONG_SECS = Number(process.env.JOURNEY_LONG_SECS ?? 600);
const HOST = `http://127.0.0.1:${HOST_PORT}`;
const STUB = `http://127.0.0.1:${STUB_PORT}`;
if (!/^http:\/\/(127\.0\.0\.1|localhost):\d+\/?$/.test(RPC)) {
  console.error("refusing: this journey runs against a local validator only");
  process.exit(2);
}
const web3 = createRequire(path.join(FRONT, "package.json"))("@solana/web3.js");

const SIZE = 2_500_000_000;
const BTC = 0;
const K = { market: 0, limit: 1, stop: 2, close: 3, cancel: 4, setSlTp: 5 };
const BUY = 0;
const SELL = 1;
const QTY = 100_000; // 0.1 BTC
const SMALL = 10_000; // 0.01 BTC
const MIN = 200; // 0.0002 BTC, the smallest BTC order

// ---------------------------------------------------------------------------------------------------- log and checks
const t0 = Date.now();
let failed = 0;
let checks = 0;
const stamp = () => `[${String(((Date.now() - t0) / 1000).toFixed(1)).padStart(6)}s]`;
const log = (s) => console.log(`${stamp()} ${s}`);
function check(ok, what) {
  checks += 1;
  if (!ok) failed += 1;
  log(`${ok ? "PASS" : "FAIL"}  ${what}`);
  return ok;
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const usd = (micro) => (Number(micro) / 1e6).toFixed(6);
const e12 = (dollars) => BigInt(Math.round(dollars * 100)) * 10_000_000_000n;

// ---------------------------------------------------------------------------------------------------- processes
const children = [];
function start(name, cmd, args, env) {
  const c = spawn(cmd, args, { cwd: REPO, env: { ...process.env, ...env }, detached: true, stdio: ["ignore", "pipe", "pipe"] });
  c.exited = new Promise((res) => c.on("exit", (code, signal) => res({ code, signal })));
  for (const s of [c.stdout, c.stderr]) s.on("data", (d) => String(d).split("\n").filter(Boolean).forEach((l) => console.log(`${stamp()}   [${name}] ${l}`)));
  children.push(c);
  return c;
}
function stop(c) {
  try { process.kill(-c.pid, "SIGKILL"); } catch { /* already gone */ }
}
const stopAll = () => children.forEach(stop);
process.on("exit", stopAll);
process.on("SIGINT", () => process.exit(130));

let serve = null;
const hostGone = () => waitFor("the host to be gone", async () => { try { await fetch(`${HOST}/health`); return false; } catch { return true; } }, 15_000);
// (re)starts the host with the given test hooks; every earlier host process is stopped first
async function restart(hooks = {}) {
  if (serve) { stop(serve); await hostGone(); }
  const env = { SETL8_LIVE_PRICE_URL: `${STUB}/`, SETL8_LIVE_BIND: `127.0.0.1:${HOST_PORT}`, COPYFILE_DISABLE: "1", SETL8_LIVE_CRASH_AFTER: "", SETL8_LIVE_HEARTBEAT_SECS: "", ...hooks };
  log(`-- serve started${Object.keys(hooks).length ? ` with ${Object.entries(hooks).map(([k, v]) => `${k}=${v}`).join(" ")}` : " without test hooks"}`);
  serve = start("serve", path.join(REPO, "scripts/devnet-rehearsal.sh"), ["selftest", "serve"], env);
  await waitFor("the host", async () => (await api("/health")).json?.ok, 30_000);
  await waitFor("a BTC price", async () => (await ok("/markets")).markets[0].mid_e12, 10_000);
}
// the request that reaches the crash hook gets no answer; the process must exit with the hook's code 86
async function expectCrash(what, request) {
  let answered = null;
  try { answered = await request(); } catch { /* the connection dies with the process */ }
  const end = await Promise.race([serve.exited, sleep(20_000).then(() => null)]);
  check(end !== null && end.code === 86 && answered === null, `${what}: the host exited at the hook (exit code ${end?.code}), the request got no answer`);
  await hostGone();
}

// ---------------------------------------------------------------------------------------------------- http
async function api(pathname, body) {
  const res = await fetch(HOST + pathname, body === undefined ? {} : { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  let json = null;
  try { json = await res.json(); } catch { /* not json */ }
  return { status: res.status, json };
}
async function ok(pathname, body) {
  const r = await api(pathname, body);
  if (r.status !== 200) throw new Error(`${body === undefined ? "GET" : "POST"} ${pathname}: HTTP ${r.status} ${JSON.stringify(r.json)}`);
  return r.json;
}
const stub = async (q) => (await fetch(`${STUB}${q}`)).json();
const price = async () => Number((await stub("/state")).mids.BTC);
async function setPrice(p) {
  const from = await price();
  await stub(`/set?BTC=${p.toFixed(2)}`);
  log(`price moved ${from} -> ${p.toFixed(2)}`);
}
async function waitFor(what, fn, timeoutMs, everyMs = 500) {
  const end = Date.now() + timeoutMs;
  for (;;) {
    try { const v = await fn(); if (v) return v; } catch (e) { if (Date.now() > end) throw new Error(`${what}: ${e.message}`); }
    if (Date.now() > end) throw new Error(`timed out after ${timeoutMs / 1000}s waiting for ${what}`);
    await sleep(everyMs);
  }
}

// ---------------------------------------------------------------------------------------------------- a trader
const conn = new web3.Connection(RPC, "confirmed");
const hex = (b) => Buffer.from(b).toString("hex");
function signBytes(kp, msg) {
  const der = Buffer.concat([Buffer.from("302e020100300506032b657004220420", "hex"), Buffer.from(kp.secretKey.slice(0, 32))]);
  return crypto.sign(null, Buffer.from(msg), crypto.createPrivateKey({ key: der, format: "der", type: "pkcs8" }));
}
// the 48-byte order (little endian): kind, market, side, qty, price, sl, tp, target nonce, client time
function orderBytes({ kind, side = 0, qty = 0, price = 0n, sl = 0n, tp = 0n, target = 0, time }) {
  const b = new Uint8Array(48);
  const v = new DataView(b.buffer);
  v.setUint8(0, kind); v.setUint16(1, BTC, true); v.setUint8(3, side);
  v.setBigUint64(4, BigInt(qty), true); v.setBigUint64(12, price, true); v.setBigUint64(20, sl, true); v.setBigUint64(28, tp, true);
  v.setUint32(36, target, true); v.setBigInt64(40, BigInt(time), true);
  return b;
}
function signingMessage(accountHex, nonce, order) {
  const head = new TextEncoder().encode("SL8LEV|");
  const m = new Uint8Array(head.length + 32 + 1 + 4 + 1 + order.length);
  let o = 0;
  m.set(head, o); o += head.length; m.set(Buffer.from(accountHex, "hex"), o); o += 32; m[o++] = 0x7c;
  new DataView(m.buffer).setUint32(o, nonce, true); o += 4; m[o++] = 0x7c; m.set(order, o);
  return m;
}
const inSync = (a) => a.chain.in_sync && a.evaluator.unposted_batches === 0 && a.evaluator.queued_events === 0;
const lastSig = (a, prefix) => a.signatures.find((s) => s.label.startsWith(prefix))?.signature;

class Trader {
  constructor(name) { this.name = name; this.kp = web3.Keypair.generate(); this.T = this.kp.publicKey.toBase58(); this.challenge = 0; }
  account() { return ok(`/account?trader=${this.T}&challenge_id=${this.challenge}`); }
  wallet() { return ok(`/wallet?trader=${this.T}`); }
  async setup() {
    await ok("/faucet", { trader: this.T });
    const buy = await ok(`/tx/open-account?trader=${this.T}&tier=0`);
    this.challenge = buy.challenge_id; this.address = buy.account;
    await this.walletSend(buy.transaction_base64);
    const a = await waitFor("the new account", () => this.account(), 15_000);
    check(a.chain.seq === 0 && a.evaluator.phase === 1 && a.chain.in_sync, `${this.name}: wallet ${this.T}, account ${this.address} bought and loaded (phase 1, seq 0)`);
  }
  async walletSend(b64) {
    const tx = web3.Transaction.from(Buffer.from(b64, "base64"));
    tx.sign(this.kp);
    const sig = await conn.sendRawTransaction(tx.serialize());
    const res = await conn.confirmTransaction({ signature: sig, ...(await conn.getLatestBlockhash()) }, "confirmed");
    if (res.value.err !== null) throw new Error(`transaction ${sig} failed: ${JSON.stringify(res.value.err)}`);
    return sig;
  }
  // market and close orders carry the current second; the pending kinds are dated 2 s ahead (never in the evaluator's past)
  async order(o) {
    const a = await this.account();
    const nonce = a.next_nonce;
    const immediate = o.kind === K.market || o.kind === K.close;
    const order = orderBytes({ ...o, time: Math.floor(Date.now() / 1000) + (immediate ? 0 : 2) });
    const sig = signBytes(this.kp, signingMessage(a.account_hex, nonce, order));
    return { nonce, ...(await api("/order", { trader: this.T, challenge_id: this.challenge, nonce, order: hex(order), sig: hex(sig) })) };
  }
  async accepted(what, o) {
    const r = await this.order(o);
    check(r.status === 200 && r.json?.accepted === true, `${this.name}: ${what} accepted (nonce ${r.nonce})${r.status === 200 ? "" : ` HTTP ${r.status} ${JSON.stringify(r.json)}`}`);
    return r;
  }
  until(what, pred, ms = 15_000) { return waitFor(`${this.name}: ${what}`, async () => { const a = await this.account(); return pred(a) ? a : null; }, ms); }
  position(qty) { return this.until(`a position of ${qty}`, (a) => a.evaluator.positions.length === 1 && a.evaluator.positions[0].qty === qty && inSync(a)); }
  flat() { return this.until("flat and in sync", (a) => a.evaluator.positions.length === 0 && a.evaluator.flat && a.chain.flat && inSync(a)); }
  async requestAdvance() {
    const p = await ok(`/tx/request-advance?trader=${this.T}&challenge_id=${this.challenge}`);
    return this.walletSend(p.transaction_base64);
  }
  pass() { return api("/pass", { trader: this.T, challenge_id: this.challenge }); }
  passDone() { return waitFor(`${this.name}: the evaluator's decision`, async () => { const r = await this.pass(); return r.status === 200 ? r.json : null; }, 30_000, 2000); }
  finalize() { return api("/finalize", { trader: this.T, challenge_id: this.challenge }); }
}


const ALLOWED = "http://127.0.0.1:3102";
const REFUSED = "http://127.0.0.1:3999";
const raw = (pathname, init) => fetch(HOST + pathname, init);
const sendTx = (tx) => api("/tx/send", { transaction_base64: Buffer.from(tx.serialize({ requireAllSignatures: false, verifySignatures: false })).toString("base64") });

// ---------------------------------------------------------------------------------------------------- the journey
async function main() {
  start("stub", process.execPath, [path.join(HERE, "price-stub.mjs"), String(STUB_PORT), "100000"], {});
  await restart();
  const A = new Trader("A");

  log("== 1. CORS: only the app origins");
  let r = await raw("/order", { method: "OPTIONS", headers: { origin: ALLOWED, "access-control-request-method": "POST", "access-control-request-headers": "content-type" } });
  check(r.status === 204 && r.headers.get("access-control-allow-origin") === ALLOWED && /POST/.test(r.headers.get("access-control-allow-methods") ?? "") && /content-type/i.test(r.headers.get("access-control-allow-headers") ?? ""), `preflight from ${ALLOWED}: HTTP ${r.status}, allow-origin ${r.headers.get("access-control-allow-origin")}, methods ${r.headers.get("access-control-allow-methods")}, headers ${r.headers.get("access-control-allow-headers")}`);
  r = await raw("/order", { method: "OPTIONS", headers: { origin: REFUSED, "access-control-request-method": "POST" } });
  check(r.status === 403 && r.headers.get("access-control-allow-origin") === null, `preflight from ${REFUSED}: HTTP ${r.status}, no allow-origin header`);
  r = await raw("/health", { headers: { origin: ALLOWED } });
  check(r.status === 200 && r.headers.get("access-control-allow-origin") === ALLOWED && /Origin/i.test(r.headers.get("vary") ?? ""), `GET /health from ${ALLOWED}: allow-origin echoed, Vary: ${r.headers.get("vary")}`);
  r = await raw("/health", { headers: { origin: REFUSED } });
  check(r.status === 200 && r.headers.get("access-control-allow-origin") === null, `GET /health from ${REFUSED}: answered without an allow-origin header (a browser will not hand it to the page)`);
  r = await raw("/health");
  check(r.status === 200 && r.headers.get("access-control-allow-origin") === null, "GET /health with no Origin (the built-in page, curl): as before, no CORS header");

  log("== 2. GET /candles (stub mode)");
  const c1 = await ok("/candles?market=0&interval=1m");
  const times = c1.candles.map((c) => c.time);
  const p0 = await price();
  check(c1.symbol === "BTC" && c1.interval === "1m" && c1.candles.length > 100 && times.every((t, i) => i === 0 || t - times[i - 1] === 60) && Math.abs(c1.candles.at(-1).close - p0) < 1, `/candles?market=0&interval=1m: ${c1.candles.length} candles, 60 s apart, ascending, last close ${c1.candles.at(-1).close.toFixed(2)} (stub price ${p0})`);
  const c2 = await ok("/candles?market=0&interval=1h");
  check(c2.candles.length > 100 && c2.candles[1].time - c2.candles[0].time === 3600 && c2.candles.every((c) => c.low <= Math.min(c.open, c.close) && c.high >= Math.max(c.open, c.close)), `/candles interval=1h: ${c2.candles.length} candles 3600 s apart, every candle well formed`);
  const bad1 = await api("/candles?market=0&interval=7m");
  const bad2 = await api("/candles?market=99&interval=1m");
  check(bad1.status === 400 && bad2.status === 400, `an unknown interval and an unknown market are refused (HTTP ${bad1.status}, ${bad2.status})`);

  log("== 3. POST /tx/send: the purchase, relayed");
  await ok("/faucet", { trader: A.T });
  const w0 = await A.wallet();
  const buy = await ok(`/tx/open-account?trader=${A.T}&tier=0`);
  A.challenge = buy.challenge_id; A.address = buy.account;
  const unsigned = web3.Transaction.from(Buffer.from(buy.transaction_base64, "base64"));
  const u = await sendTx(unsigned);
  check(u.status === 400 && /not fully signed/.test(u.json?.error ?? ""), `an unsigned open_account is refused (HTTP ${u.status}: ${u.json?.error})`);
  const transfer = new web3.Transaction({ feePayer: A.kp.publicKey, recentBlockhash: unsigned.recentBlockhash }).add(web3.SystemProgram.transfer({ fromPubkey: A.kp.publicKey, toPubkey: web3.Keypair.generate().publicKey, lamports: 1_000_000 }));
  transfer.sign(A.kp);
  const t = await sendTx(transfer);
  const w1 = await A.wallet();
  check(t.status === 400 && /relays only/.test(t.json?.error ?? "") && w1.sol_lamports === w0.sol_lamports, `a signed SOL transfer is refused (HTTP ${t.status}: ${t.json?.error}); the wallet's SOL is unchanged (nothing was sent)`);
  const junk = await api("/tx/send", { transaction_base64: "AAAA" });
  check(junk.status === 400, `bytes that are not a transaction are refused (HTTP ${junk.status})`);
  unsigned.sign(A.kp);
  const sent = await sendTx(unsigned);
  check(sent.status === 200 && sent.json?.instruction === "open_account" && typeof sent.json?.signature === "string" && sent.json.signature.length > 80, `the wallet-signed open_account is relayed (HTTP ${sent.status}, ${sent.json?.instruction}) [${sent.json?.signature}]`);
  const w2 = await waitFor("the account in GET /wallet", async () => { const w = await A.wallet(); return w.accounts.some((x) => x.account === A.address) ? w : null; }, 20_000);
  check(w2.accounts.length === 1 && w2.test_usdc_micro === w0.test_usdc_micro - buy.total_micro, `GET /wallet lists the new account ${A.address}; test USDC ${usd(w0.test_usdc_micro)} -> ${usd(w2.test_usdc_micro)} (the price and the fee, ${usd(buy.total_micro)})`);
  let a = await waitFor("the account loaded", () => A.account(), 15_000);
  check(a.chain.seq === 0 && a.evaluator.phase === 1 && a.chain.in_sync, "the account is loaded: phase 1, seq 0, in sync");

  log("== 4. GET /trades");
  let tr = await ok(`/trades?trader=${A.T}&challenge_id=${A.challenge}`);
  check(tr.trades.length === 0 && tr.summary.closed === 0 && tr.summary.fees_micro === 0, "a new account has no trades");
  await A.accepted("market buy 0.1 BTC", { kind: K.market, side: BUY, qty: QTY });
  await A.position(QTY);
  log("holding 50 s (the quick-trade window is 45 s) ...");
  await sleep(50_000);
  await setPrice((await price()) * 1.024);
  await sleep(2500);
  await A.accepted("close", { kind: K.close });
  a = await A.flat();
  tr = await ok(`/trades?trader=${A.T}&challenge_id=${A.challenge}`);
  const one = tr.trades[0] ?? {};
  const net = (one.credited_micro ?? 0) - tr.summary.fees_micro;
  check(tr.trades.length === 1 && one.market === 0 && one.symbol === "BTC" && one.side === "long" && one.qty === QTY && one.reason === "Manual" && one.quick === false && one.phase === 1 && one.closed_at - one.opened_at >= 45, `one closed trade: ${one.symbol} ${one.side} qty ${one.qty}, entry ${Number(one.entry_e12) / 1e12}, exit ${Number(one.exit_e12) / 1e12}, reason ${one.reason}, held ${one.closed_at - one.opened_at} s, phase ${one.phase}`);
  check(one.pnl_micro > 0 && one.credited_micro === one.pnl_micro && net === a.chain.balance_micro - SIZE && tr.summary.closed === 1 && tr.summary.wins === 1 && tr.summary.credited_micro === one.credited_micro && one.fees_micro === tr.summary.fees_micro, `the numbers agree with the account: P&L ${usd(one.pnl_micro)} credited ${usd(one.credited_micro)} - fees ${usd(tr.summary.fees_micro)} = ${usd(net)} = balance change ${usd(a.chain.balance_micro - SIZE)}`);
  await restart();
  const tr2 = await ok(`/trades?trader=${A.T}&challenge_id=${A.challenge}`);
  check(JSON.stringify(tr2) === JSON.stringify(tr), "after a restart the replayed log gives exactly the same /trades answer");

  log("== 5. POST /tx/send: request_advance, then the pass, the payout and GET /vault");
  const v0 = await ok("/vault");
  check(v0.pools.length === 2 && v0.pools[0].symbol === "USDC" && typeof v0.pools[0].balance_micro === "number" && v0.cycle_active === false && v0.min_gap_secs === 432000 && Array.isArray(v0.host_claims) && v0.host_claims.length === 0, `GET /vault: USDC pool ${usd(v0.pools[0].balance_micro)}, USDT pool ${usd(v0.pools[1].balance_micro)}, open claims ${v0.open_claims_count} (${usd(v0.open_claims_total_micro)}), last cycle ${v0.last_cycle_started_at}, next allowed ${v0.next_cycle_allowed_at}`);
  check(a.chain.balance_micro - SIZE >= SIZE * 0.08, `the closed balance ${usd(a.chain.balance_micro)} is past the target ${usd(SIZE * 1.08)}`);
  const relayAdvance = async () => {
    const p = await ok(`/tx/request-advance?trader=${A.T}&challenge_id=${A.challenge}`);
    const tx = web3.Transaction.from(Buffer.from(p.transaction_base64, "base64"));
    tx.sign(A.kp);
    const s = await sendTx(tx);
    if (s.status === 200) await conn.confirmTransaction({ signature: s.json.signature, ...(await conn.getLatestBlockhash()) }, "confirmed");
    return s;
  };
  const adv = await relayAdvance();
  check(adv.status === 200 && adv.json?.instruction === "request_advance", `the wallet-signed request_advance is relayed (HTTP ${adv.status}) [${adv.json?.signature}]`);
  const d1 = await A.passDone();
  a = await A.until("phase 2", (x) => x.evaluator.phase === 2 && x.chain.phase === 2 && inSync(x));
  check(d1.decision === "confirmed" && a.chain.balance_micro === SIZE, `POST /pass: ${d1.decision}; phase 2 started with a fresh balance`);
  // phase 2: win again, pass, wait out the selftest delay, finalize, settle
  await A.accepted("phase 2: market buy 0.1 BTC", { kind: K.market, side: BUY, qty: QTY });
  await A.position(QTY);
  log("holding 50 s ...");
  await sleep(50_000);
  await setPrice((await price()) * 1.024);
  await sleep(2500);
  await A.accepted("phase 2: close", { kind: K.close });
  a = await A.flat();
  const adv2 = await relayAdvance();
  const d2 = await A.passDone();
  check(adv2.status === 200 && d2.decision === "confirmed", `phase 2: request_advance relayed, POST /pass: ${d2.decision}`);
  const tConfirm = Date.now();
  log("waiting out the selftest pass delay ...");
  const fin = await waitFor("finalize_pass", async () => { const x = await A.finalize(); return x.status === 200 ? x.json : null; }, 180_000, 5000);
  check(fin.phase === 3 && typeof fin.claim === "string", `POST /finalize ${((Date.now() - tConfirm) / 1000).toFixed(0)} s after the confirmation: phase ${fin.phase}, claim ${fin.claim}`);
  const v1 = await ok("/vault");
  check(v1.host_claims.length === 1 && v1.host_claims[0].claim === fin.claim && v1.host_claims[0].owed_micro === 200_000_000 && v1.open_claims_count === v0.open_claims_count + 1 && v1.open_claims_total_micro === v0.open_claims_total_micro + 200_000_000, `GET /vault after the finalize: one host claim of ${usd(v1.host_claims[0]?.owed_micro ?? 0)}, open claims ${v0.open_claims_count} -> ${v1.open_claims_count}`);
  const usdc0 = (await A.wallet()).test_usdc_micro;
  const s1 = await ok("/settle", {});
  const usdc1 = (await A.wallet()).test_usdc_micro;
  const v2 = await ok("/vault");
  check(usdc1 - usdc0 === 200_000_000 && v2.host_claims.length === 0 && v2.open_claims_count === v0.open_claims_count && v2.cycle_active === false && v2.last_cycle_started_at > v0.last_cycle_started_at && v2.next_cycle_allowed_at === v2.last_cycle_started_at + 432000 && v2.cycle_id === v0.cycle_id + 1, `POST /settle paid ${usd(usdc1 - usdc0)} (${s1.claims} claim); GET /vault: no host claim left, cycle ${v0.cycle_id} -> ${v2.cycle_id}, last cycle ${v2.last_cycle_started_at}, next allowed ${v2.next_cycle_allowed_at} (+432000 s)`);
  tr = await ok(`/trades?trader=${A.T}&challenge_id=${A.challenge}`);
  check(tr.trades.length === 2 && tr.trades[1].phase === 2 && tr.summary.closed === 2, `GET /trades now lists both trades (phases ${tr.trades.map((x) => x.phase).join(", ")})`);

  log("== 6. one-click trading: a session key delegated by the wallet (POST /session), its orders, a restart");
  const sessionKey = web3.Keypair.generate();
  const sessionB58 = sessionKey.publicKey.toBase58();
  const expiry = Math.floor(Date.now() / 1000) + 3600;
  const delegation = Buffer.from(`SL8LEV-SESSION|${A.address}|${sessionB58}|${expiry}`);
  const strangerSig = signBytes(sessionKey, delegation);
  const s0 = await api("/session", { trader: A.T, challenge_id: A.challenge, session: sessionB58, expiry, sig: hex(strangerSig) });
  check(s0.status === 400 && /not signed/.test(s0.json?.error ?? ""), `a delegation signed by the session key itself is refused (HTTP ${s0.status}: ${s0.json?.error})`);
  const tooLong = await api("/session", { trader: A.T, challenge_id: A.challenge, session: sessionB58, expiry: expiry + 13 * 3600, sig: hex(signBytes(A.kp, Buffer.from(`SL8LEV-SESSION|${A.address}|${sessionB58}|${expiry + 13 * 3600}`))) });
  check(tooLong.status === 400 && /12 hours/.test(tooLong.json?.error ?? ""), `a session longer than 12 h is refused (HTTP ${tooLong.status})`);
  // an order signed by the session key BEFORE the delegation is refused
  const bySession = async (o) => {
    const acc = await A.account();
    const nonce = acc.next_nonce;
    const immediate = o.kind === K.market || o.kind === K.close;
    const order = orderBytes({ ...o, time: Math.floor(Date.now() / 1000) + (immediate ? 0 : 2) });
    const sig = signBytes(sessionKey, signingMessage(acc.account_hex, nonce, order));
    return api("/order", { trader: A.T, challenge_id: A.challenge, nonce, order: hex(order), sig: hex(sig) });
  };
  const early = await bySession({ kind: K.market, side: BUY, qty: SMALL });
  check(early.status === 422 && /BadSignature/.test(early.json?.error ?? ""), `before the delegation a session-signed order is refused (HTTP ${early.status}: ${early.json?.error})`);
  const sOk = await api("/session", { trader: A.T, challenge_id: A.challenge, session: sessionB58, expiry, sig: hex(signBytes(A.kp, delegation)) });
  check(sOk.status === 200 && sOk.json?.session === sessionB58, `the wallet's delegation is accepted (HTTP ${sOk.status}), expiry ${expiry}`);
  const o1 = await bySession({ kind: K.market, side: BUY, qty: SMALL });
  check(o1.status === 200 && o1.json?.accepted === true, `a session-signed market buy is accepted with no wallet signature (HTTP ${o1.status})`);
  await A.position(SMALL);
  const o2 = await bySession({ kind: K.close });
  check(o2.status === 200, `a session-signed close is accepted (HTTP ${o2.status})`);
  a = await A.flat();
  const stranger = web3.Keypair.generate();
  const acc = await A.account();
  const order = orderBytes({ kind: K.market, side: BUY, qty: SMALL, time: Math.floor(Date.now() / 1000) });
  const o3 = await api("/order", { trader: A.T, challenge_id: A.challenge, nonce: acc.next_nonce, order: hex(order), sig: hex(signBytes(stranger, signingMessage(acc.account_hex, acc.next_nonce, order))) });
  check(o3.status === 422 && /BadSignature/.test(o3.json?.error ?? ""), `an order signed by an undelegated key is still refused (HTTP ${o3.status})`);
  const headBefore = { seq: a.evaluator.seq, head: a.evaluator.head, trades: (await ok(`/trades?trader=${A.T}&challenge_id=${A.challenge}`)).trades.length };
  await restart();
  const after = await A.account();
  const tradesAfter = (await ok(`/trades?trader=${A.T}&challenge_id=${A.challenge}`)).trades.length;
  check(after.evaluator.seq === headBefore.seq && after.evaluator.head === headBefore.head && after.chain.in_sync && tradesAfter === headBefore.trades, `after a restart the log with the delegation and the session-signed orders replays to the same head (seq ${after.evaluator.seq}), in sync, ${tradesAfter} trades`);
  const o4 = await bySession({ kind: K.market, side: BUY, qty: SMALL });
  check(o4.status === 200, `after the restart the session still signs (HTTP ${o4.status})`);
  await A.position(SMALL);
  await A.accepted("close (wallet-signed: both keys work)", { kind: K.close });
  await A.flat();

  log(`== result: ${checks - failed} of ${checks} checks passed${failed ? `, ${failed} FAILED` : ""}`);
}

main().then(() => { stopAll(); process.exit(failed ? 1 : 0); }, (e) => { log(`FAIL  the journey stopped: ${e.message}`); stopAll(); process.exit(1); });
