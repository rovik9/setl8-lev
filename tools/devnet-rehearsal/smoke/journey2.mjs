// Second local selftest of the live evaluator host (`serve`): the paths journey.mjs does not reach.
//
//   crash after confirm_pass (phase 1 and phase 2), after finalize_pass, and between the logged decision and its transaction;
//   reject_pass (a pending order makes the evaluator refuse a request the program accepted), also with a crash right after it;
//   limit, stop, cancel and set-SL/TP orders through POST /order; the heartbeat batch; two traders interleaved, one failing;
//   a second /settle inside the vault's minimum gap; a restart with a long input log (a position held for 10 minutes).
//
// Prerequisites: `scripts/devnet-rehearsal.sh selftest start` and `selftest run --only S0,S1` on a FRESH local validator (the first
// /settle must be the vault's first payout cycle). The script starts and stops its own price stub and its own `serve` processes (with
// the localnet-only test hooks SETL8_LIVE_CRASH_AFTER and SETL8_LIVE_HEARTBEAT_SECS); nothing else is started or stopped.
//
//   node tools/devnet-rehearsal/smoke/journey2.mjs          (about 14 minutes)
//
// Environment (all optional): JOURNEY_RPC (default http://127.0.0.1:8899; a non-loopback URL is refused), JOURNEY_HOST_PORT (8797),
// JOURNEY_STUB_PORT (8798), SETL8_FRONT (~/Documents/setl8-front), SETL8_DEVNET_LEV_DIR (~/.setl8-devnet-lev; only the public files
// work-localnet/live/claims.json and <account>.jsonl are read), JOURNEY_LONG_SECS (600).
// Output: public data only. The trader keys are generated in memory and never printed.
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

// several traders buy 0.1 BTC, hold past the quick-trade window together, the price rises 2.4%, they close above +8%
async function winTogether(traders, label) {
  for (const t of traders) await t.accepted(`${label}: market buy 0.1 BTC`, { kind: K.market, side: BUY, qty: QTY });
  for (const t of traders) await t.position(QTY);
  log("holding 50 s (the quick-trade window is 45 s) ...");
  await holdLoaded(50_000);
  await setPrice((await price()) * 1.024);
  await sleep(2500);
  for (const t of traders) await t.accepted(`${label}: close`, { kind: K.close });
  for (const t of traders) {
    const a = await t.flat();
    check(a.chain.balance_micro - SIZE >= SIZE * 0.08, `${t.name}: ${label}: flat, in sync at seq ${a.chain.seq}, closed balance ${usd(a.chain.balance_micro)} (target ${usd(SIZE * 1.08)})`);
  }
}

// the long-log account must stay loaded (a host is loaded on first access after a restart): it is read every few seconds
let longTrader = null;
async function holdLoaded(ms) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    if (longTrader) { try { await longTrader.account(); } catch { /* the host is restarting */ } }
    await sleep(Math.min(3000, Math.max(0, end - Date.now())));
  }
}
const claimsFile = () => { try { return JSON.parse(fs.readFileSync(path.join(LIVE_DIR, "claims.json"), "utf8")); } catch { return []; } };

// ---------------------------------------------------------------------------------------------------- the journey
async function main() {
  start("stub", process.execPath, [path.join(HERE, "price-stub.mjs"), String(STUB_PORT), "100000"], {});
  const [A, B, C, D] = ["A", "B", "C", "D"].map((n) => new Trader(n));

  log("== 0. four traders, four accounts; D opens the position that is held for the long-log restart");
  await restart({ SETL8_LIVE_CRASH_AFTER: "confirm_pass" });
  for (const t of [A, B, C, D]) await t.setup();
  await D.accepted("market buy 0.0002 BTC (held to the end)", { kind: K.market, side: BUY, qty: MIN });
  await D.position(MIN);
  const tLong = Date.now();
  longTrader = D;
  // the long-log account is read every 3 s for the whole run, so it is loaded again right after every restart and sampled throughout
  const keepLoaded = setInterval(() => { D.account().catch(() => {}); }, 3000);

  log("== 1. crash after confirm_pass in phase 1");
  await winTogether([A, B], "phase 1");
  await A.requestAdvance();
  await expectCrash("A: POST /pass with SETL8_LIVE_CRASH_AFTER=confirm_pass", () => A.pass());
  await restart();
  let a = await A.account();
  check(a.evaluator.phase === 2 && a.chain.phase === 2 && a.chain.pass_pending === 0 && !a.evaluator.frozen && a.chain.in_sync && a.error === null && a.chain.balance_micro === SIZE, `A after the restart: phase ${a.evaluator.phase} in the evaluator and ${a.chain.phase} on chain, in sync, not frozen, balance ${usd(a.chain.balance_micro)}`);
  await A.accepted("phase 2: market buy 0.1 BTC (trading works after the repair)", { kind: K.market, side: BUY, qty: QTY });
  await A.position(QTY);
  const tA2 = Date.now();

  log("== 2. reject_pass: a pending order is left while the program accepts the request");
  const p0 = await price();
  const lim = await B.accepted(`limit buy 0.01 BTC at ${(p0 * 0.5).toFixed(2)} (far below the market: it stays pending)`, { kind: K.limit, side: BUY, qty: SMALL, price: e12(p0 * 0.5) });
  await B.until("the pending order", (x) => x.evaluator.pending_orders.length === 1 && x.evaluator.positions.length === 0);
  let sigReq = await B.requestAdvance();
  check(true, `B: request_advance accepted by the program with a pending order in the evaluator [${sigReq}]`);
  const rej = await B.passDone();
  let b = await B.account();
  check(rej.decision === "rejected" && b.chain.pass_pending === 0 && b.chain.phase === 1 && !b.evaluator.frozen && Boolean(lastSig(b, "reject_pass")), `B: POST /pass -> ${rej.decision} (${rej.reason}); chain pass state ${b.chain.pass_pending}, phase ${b.chain.phase}, evaluator not frozen [reject_pass ${lastSig(b, "reject_pass")}]`);

  log("== 3. crash after reject_pass");
  await restart({ SETL8_LIVE_CRASH_AFTER: "reject_pass" });
  await A.account();
  b = await B.account();
  check(b.evaluator.pending_orders.length === 1 && !b.evaluator.frozen, "B after the restart: the pending order is still there, not frozen");
  sigReq = await B.requestAdvance();
  await expectCrash("B: POST /pass with SETL8_LIVE_CRASH_AFTER=reject_pass", () => B.pass());
  await restart({ SETL8_LIVE_HEARTBEAT_SECS: "10" });
  await A.account();
  b = await B.account();
  check(b.chain.pass_pending === 0 && b.chain.phase === 1 && !b.evaluator.frozen && b.chain.in_sync && b.error === null, `B after the restart: the rejected request is closed on chain (pass state ${b.chain.pass_pending}), evaluator not frozen, in sync`);

  log("== 4. cancel, then the same request is confirmed");
  await B.accepted(`cancel of the pending limit (target nonce ${lim.nonce})`, { kind: K.cancel, target: lim.nonce });
  b = await B.until("no pending order", (x) => x.evaluator.pending_orders.length === 0);
  check(b.evaluator.positions.length === 0, "B: the cancelled order is gone, no position");
  await B.requestAdvance();
  const conf = await B.passDone();
  b = await B.account();
  check(conf.decision === "confirmed" && b.chain.phase === 2 && b.evaluator.phase === 2, `B: POST /pass -> ${conf.decision}; phase 2 on chain and in the evaluator`);

  log("== 5. heartbeat batch (SETL8_LIVE_HEARTBEAT_SECS=10): a position, no trades");
  const d0 = await D.account();
  const d1 = await D.until("a heartbeat on chain", (x) => x.chain.seq > d0.chain.seq && inSync(x), 40_000);
  check(d1.evaluator.positions.length === 1 && d1.evaluator.trades_closed === d0.evaluator.trades_closed && d1.chain.balance_micro === d0.chain.balance_micro, `D: seq ${d0.chain.seq} -> ${d1.chain.seq} with no order sent, position unchanged, in sync [${lastSig(d1, "post_journal")}]`);
  const d2 = await D.until("a second heartbeat", (x) => x.chain.seq > d1.chain.seq && inSync(x), 40_000);
  check(true, `D: a second heartbeat, seq ${d2.chain.seq}`);

  log("== 6. crash after confirm_pass in phase 2");
  await holdLoaded(Math.max(0, 50_000 - (Date.now() - tA2)));
  await setPrice((await price()) * 1.024);
  await sleep(2500);
  await A.accepted("phase 2: close", { kind: K.close });
  a = await A.flat();
  check(a.chain.balance_micro - SIZE >= SIZE * 0.08, `A: phase 2: closed balance ${usd(a.chain.balance_micro)}`);
  await restart({ SETL8_LIVE_CRASH_AFTER: "confirm_pass" });
  await D.account();
  const usdcA0 = (await A.wallet()).test_usdc_micro;
  await A.requestAdvance();
  await expectCrash("A: POST /pass with SETL8_LIVE_CRASH_AFTER=confirm_pass", () => A.pass());
  await restart({ SETL8_LIVE_CRASH_AFTER: "finalize_pass" });
  await D.account();
  a = await A.account();
  const tConfirm = Date.now();
  check(a.evaluator.frozen && a.evaluator.phase === 2 && a.chain.pass_pending === 2 && a.chain.phase === 2 && a.error === null, `A after the restart: evaluator frozen in phase 2, chain confirmed (pass state ${a.chain.pass_pending}, proposed at ${a.chain.pass_proposed_at})`);
  const again = await A.pass();
  check(again.status === 200 && again.json.decision === "already confirmed", `A: POST /pass -> "${again.json?.decision}"`);
  const early = await A.finalize();
  check(early.status === 409 && /0x1787/.test(early.json?.error ?? ""), `A: POST /finalize before the delay is refused (HTTP ${early.status}, 6023 PassDelayNotElapsed)`);

  log("== 7. while the delay runs: limit, stop, cancel and set-SL/TP orders (B, phase 2)");
  const P = await price();
  await B.accepted(`limit buy 0.01 BTC at ${(P * 0.99).toFixed(2)}`, { kind: K.limit, side: BUY, qty: SMALL, price: e12(P * 0.99) });
  b = await B.until("the limit resting", (x) => x.evaluator.pending_orders.length === 1 && x.evaluator.positions.length === 0);
  check(b.evaluator.pending_orders[0].kind === K.limit, `B: the limit rests above no fill at ${P} (pending 1, no position)`);
  await setPrice(P * 0.985);
  b = await B.until("the limit fill", (x) => x.evaluator.positions.length === 1 && x.evaluator.pending_orders.length === 0 && inSync(x));
  check(b.evaluator.positions[0].qty === SMALL, `B: the limit filled when the price crossed: long ${b.evaluator.positions[0].qty}, entry ${b.evaluator.positions[0].avg_entry_e12}, seq ${b.chain.seq} [${lastSig(b, "post_journal")}]`);
  await B.accepted(`set SL at ${(P * 0.975).toFixed(2)}`, { kind: K.setSlTp, sl: e12(P * 0.975) });
  b = await B.until("the stop loss on the position", (x) => x.evaluator.positions[0]?.sl_e12 === String(e12(P * 0.975)));
  check(true, `B: the position carries SL ${b.evaluator.positions[0].sl_e12}`);
  const balBefore = b.chain.balance_micro;
  await setPrice(P * 0.97);
  b = await B.flat();
  check(b.chain.balance_micro < balBefore && b.evaluator.status === "active", `B: the SL closed the position with no order sent: flat, balance ${usd(balBefore)} -> ${usd(b.chain.balance_micro)}, seq ${b.chain.seq} [${lastSig(b, "post_journal")}]`);
  await B.accepted(`stop buy 0.01 BTC at ${(P * 0.98).toFixed(2)} (above the market)`, { kind: K.stop, side: BUY, qty: SMALL, price: e12(P * 0.98) });
  await B.until("the stop resting", (x) => x.evaluator.pending_orders.length === 1 && x.evaluator.positions.length === 0);
  await setPrice(P * 0.985);
  b = await B.until("the stop fill", (x) => x.evaluator.positions.length === 1 && x.evaluator.pending_orders.length === 0 && inSync(x));
  check(b.evaluator.positions[0].qty === SMALL, `B: the stop filled when the price rose through it: long ${b.evaluator.positions[0].qty}, entry ${b.evaluator.positions[0].avg_entry_e12}`);
  const far = await B.accepted(`limit sell 0.01 BTC at ${(P * 2).toFixed(2)} (far above)`, { kind: K.limit, side: SELL, qty: SMALL, price: e12(P * 2) });
  await B.until("the sell limit resting", (x) => x.evaluator.pending_orders.length === 1);
  await B.accepted(`cancel (target nonce ${far.nonce})`, { kind: K.cancel, target: far.nonce });
  b = await B.until("the cancel", (x) => x.evaluator.pending_orders.length === 0);
  check(b.evaluator.positions.length === 1, "B: the pending sell limit is cancelled, the position is untouched");
  await B.accepted("close", { kind: K.close });
  await B.flat();

  log("== 8. two traders at once, interleaved; one fails, the other does not notice");
  await B.accepted("market sell 0.01 BTC (short)", { kind: K.market, side: SELL, qty: SMALL });
  await C.accepted("market buy 0.1 BTC (long)", { kind: K.market, side: BUY, qty: QTY });
  await B.accepted("market sell 0.01 BTC more", { kind: K.market, side: SELL, qty: SMALL });
  b = await B.position(-2 * SMALL);
  let c = await C.position(QTY);
  check(inSync(b) && inSync(c), `B short ${b.evaluator.positions[0].qty} (seq ${b.chain.seq}) and C long ${c.evaluator.positions[0].qty} (seq ${c.chain.seq}), both in sync`);
  await setPrice((await price()) * 0.968);
  c = await C.until("the failed account on chain", (x) => x.chain.status !== 0 && x.evaluator.status.startsWith("failed") && x.evaluator.unposted_batches === 0, 20_000);
  check(Boolean(lastSig(c, "report_fail")) && c.chain.in_sync, `C: ${c.evaluator.status}, chain status ${c.chain.status}, balance ${usd(c.chain.balance_micro)} [report_fail ${lastSig(c, "report_fail")}]`);
  b = await B.account();
  check(b.evaluator.status === "active" && b.chain.status === 0 && b.evaluator.positions.length === 1 && b.error === null, "B: still active, its position open, no error");
  await B.accepted("close", { kind: K.close });
  b = await B.flat();
  check(b.evaluator.status === "active", `B: closed and in sync at seq ${b.chain.seq}, balance ${usd(b.chain.balance_micro)}`);
  const refused = await C.order({ kind: K.market, side: BUY, qty: SMALL });
  check(refused.status === 422, `C: an order on the failed account is refused (HTTP ${refused.status} ${refused.json?.error})`);

  log("== 9. crash after finalize_pass");
  log("waiting out the pass delay ...");
  let crashed = false;
  for (let i = 0; i < 40 && !crashed; i++) {
    let r = null;
    try { r = await A.finalize(); } catch { /* the hook */ }
    if (r === null) { crashed = true; break; }
    if (r.status !== 409) throw new Error(`finalize: HTTP ${r.status} ${JSON.stringify(r.json)}`);
    await holdLoaded(5000);
  }
  const end = await Promise.race([serve.exited, sleep(20_000).then(() => null)]);
  check(crashed && end?.code === 86, `A: POST /finalize ${((Date.now() - tConfirm) / 1000).toFixed(0)} s after the restart: the host exited at the hook after finalize_pass landed (exit code ${end?.code})`);
  await hostGone();
  check(claimsFile().length === 0, "claims.json holds no claim yet (the finalize was not written down)");
  await restart();
  await D.account();
  a = await A.account();
  check(a.evaluator.phase === 3 && a.chain.phase === 3 && !a.evaluator.frozen && a.chain.pass_pending === 0 && a.chain.in_sync && a.error === null, `A after the restart: phase ${a.evaluator.phase} started in the evaluator and on chain, not frozen, in sync`);
  let claims = claimsFile();
  check(claims.length === 1 && claims[0][1] === A.T, `claims.json now holds the claim ${claims[0]?.[0]} of A`);
  const twice = await A.finalize();
  check(twice.status === 409 && /no confirmed pass/.test(twice.json?.error ?? ""), `A: a second POST /finalize is refused cleanly (HTTP ${twice.status}: ${twice.json?.error})`);
  const s1 = await ok("/settle", {});
  const usdcA1 = (await A.wallet()).test_usdc_micro;
  check(usdcA1 - usdcA0 === 200_000_000 && claimsFile().length === 0, `POST /settle: ${s1.claims} claim, owed ${usd(s1.owed_micro ?? 0)}; A's test USDC ${usd(usdcA0)} -> ${usd(usdcA1)} (+${usd(usdcA1 - usdcA0)}); claims.json is empty again [settle_claims ${s1.signatures?.find((x) => x.label === "settle_claims")?.signature}]`);

  log("== 10. crash after the decision is logged, before any transaction");
  await winTogether([A], "phase 3");
  await restart({ SETL8_LIVE_CRASH_AFTER: "decision" });
  await D.account();
  await A.requestAdvance();
  await expectCrash("A: POST /pass with SETL8_LIVE_CRASH_AFTER=decision", () => A.pass());
  await restart();
  await D.account();
  a = await A.account();
  const confirms = a.signatures.filter((x) => x.label.startsWith("confirm_pass"));
  check(a.chain.pass_pending === 2 && a.evaluator.frozen && confirms.length === 1 && a.error === null, `A after the restart: the logged decision was completed on load: exactly ${confirms.length} confirm_pass sent by this process [${confirms[0]?.signature}], chain pass state ${a.chain.pass_pending}`);
  const tConfirm3 = Date.now();
  const once = await A.pass();
  a = await A.account();
  check(once.status === 200 && once.json.decision === "already confirmed" && a.signatures.filter((x) => x.label.startsWith("confirm_pass")).length === 1, `A: POST /pass -> "${once.json?.decision}", still one confirm_pass`);

  log("== 11. a second /settle inside the vault's minimum gap");
  log("waiting out the pass delay ...");
  const fin = await waitFor("finalize_pass", async () => { await D.account(); const r = await A.finalize(); return r.status === 200 ? r.json : null; }, 180_000, 5000);
  check(fin.phase === 4 && typeof fin.claim === "string", `A: POST /finalize ${((Date.now() - tConfirm3) / 1000).toFixed(0)} s after the confirmation: phase ${fin.phase}, claim ${fin.claim} [${fin.signature}]`);
  claims = claimsFile();
  const usdcA2 = (await A.wallet()).test_usdc_micro;
  const s2 = await api("/settle", {});
  check(s2.status === 409 && /minimum gap/.test(s2.json?.error ?? "") && /No transaction was sent/.test(s2.json?.error ?? ""), `POST /settle again: HTTP ${s2.status} ${String(s2.json?.error).slice(0, 400)}`);
  const s3 = await api("/settle", {});
  const after = claimsFile();
  check(s3.status === s2.status && after.length === 1 && after[0][0] === fin.claim && (await A.wallet()).test_usdc_micro === usdcA2, `a third POST /settle gives the same answer (HTTP ${s3.status}); the claim ${after[0]?.[0]} stays in claims.json; A's test USDC unchanged`);
  a = await A.account();
  check(a.chain.phase === 4 && a.evaluator.phase === 4 && a.chain.in_sync && a.error === null, "A: phase 4, in sync, unaffected by the refused payout cycle");

  log(`== 12. restart with a long log (D's position held ${LONG_SECS} s)`);
  await holdLoaded(Math.max(0, LONG_SECS * 1000 - (Date.now() - tLong)));
  clearInterval(keepLoaded);
  await sleep(1500);
  const dBefore = await D.account();
  const logFile = path.join(LIVE_DIR, `${D.address}.jsonl`);
  const text = fs.readFileSync(logFile, "utf8");
  const lines = text.split("\n").filter(Boolean).length;
  await restart();
  const tLoad = Date.now();
  const dAfter = await D.account();
  const ms = Date.now() - tLoad;
  check(dAfter.evaluator.seq === dBefore.evaluator.seq && dAfter.evaluator.head === dBefore.evaluator.head && dAfter.chain.in_sync && dAfter.evaluator.positions.length === 1, `D: position held ${((Date.now() - tLong) / 1000).toFixed(0)} s, log ${lines} lines / ${text.length} bytes; the first GET /account after the restart took ${ms} ms; same seq ${dAfter.evaluator.seq} and head, in sync, position there`);
  const t2 = Date.now();
  await D.account();
  log(`   (a second GET /account, already loaded: ${Date.now() - t2} ms)`);
  await D.accepted("close", { kind: K.close });
  const dEnd = await D.flat();
  check(dEnd.evaluator.status === "active", `D: closed, in sync at seq ${dEnd.chain.seq}, balance ${usd(dEnd.chain.balance_micro)}`);

  log(`== result: ${checks - failed} of ${checks} checks passed${failed ? `, ${failed} FAILED` : ""}`);
}

main().then(() => { stopAll(); process.exit(failed ? 1 : 0); }, (e) => { log(`FAIL  the journey stopped: ${e.message}`); stopAll(); process.exit(1); });
