// Local selftest of the live evaluator host (`serve`): one trader with a freshly generated in-memory keypair goes the whole way on the
// LOCAL validator: faucet, purchase, a signed market order, the journal on chain, the pass in phase 1 and 2, the pass delay, the payout,
// the refusals, a failed account and a restart of the host with a position open.
//
// Prerequisites (see handover/live-host.md): `scripts/devnet-rehearsal.sh selftest start` and `selftest run --only S0,S1`.
// The script starts and stops its own price stub and its own `serve` process (it has to kill and restart the host for the recovery
// step); nothing else is started or stopped. Node 22; `@solana/web3.js` is taken from the front repo's node_modules (no install).
//
//   node tools/devnet-rehearsal/smoke/journey.mjs
//
// Environment (all optional): JOURNEY_RPC (default http://127.0.0.1:8899, the local validator; a non-loopback URL is refused),
// JOURNEY_HOST_PORT (8797), JOURNEY_STUB_PORT (8798), SETL8_FRONT (~/Documents/setl8-front).
// Output: public data only (addresses, signatures, amounts). The trader key never leaves this process and is never printed.
import { spawn } from "node:child_process";
import crypto from "node:crypto";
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
const HOST = `http://127.0.0.1:${HOST_PORT}`;
const STUB = `http://127.0.0.1:${STUB_PORT}`;
if (!/^http:\/\/(127\.0\.0\.1|localhost):\d+\/?$/.test(RPC)) {
  console.error("refusing: this journey runs against a local validator only");
  process.exit(2);
}
const web3 = createRequire(path.join(FRONT, "package.json"))("@solana/web3.js");

const TIER = 0; // the $2,500 account
const SIZE = 2_500_000_000;
const QTY = 100_000; // 0.1 BTC in 1e-6 units
const BTC = 0;
const KIND_MARKET = 0;
const KIND_CLOSE = 3;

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

// ---------------------------------------------------------------------------------------------------- processes
const children = [];
function start(name, cmd, args, env) {
  const c = spawn(cmd, args, { cwd: REPO, env: { ...process.env, ...env }, detached: true, stdio: ["ignore", "pipe", "pipe"] });
  for (const s of [c.stdout, c.stderr]) s.on("data", (d) => String(d).split("\n").filter(Boolean).forEach((l) => console.log(`${stamp()}   [${name}] ${l}`)));
  children.push(c);
  return c;
}
// the script runs the driver as a child of bash: the whole process group is stopped
function stop(c, signal = "SIGKILL") {
  try { process.kill(-c.pid, signal); } catch { /* already gone */ }
}
function stopAll() {
  for (const c of children) stop(c);
}
process.on("exit", stopAll);
process.on("SIGINT", () => process.exit(130));

const startStub = () => start("stub", process.execPath, [path.join(HERE, "price-stub.mjs"), String(STUB_PORT), "100000"], {});
const startServe = () => start("serve", path.join(REPO, "scripts/devnet-rehearsal.sh"), ["selftest", "serve"], {
  SETL8_LIVE_PRICE_URL: `${STUB}/`,
  SETL8_LIVE_BIND: `127.0.0.1:${HOST_PORT}`,
  COPYFILE_DISABLE: "1",
});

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
async function waitFor(what, fn, timeoutMs, everyMs = 500) {
  const end = Date.now() + timeoutMs;
  let last;
  for (;;) {
    try { last = await fn(); if (last) return last; } catch (e) { last = undefined; if (Date.now() > end) throw new Error(`${what}: ${e.message}`); }
    if (Date.now() > end) throw new Error(`timed out after ${timeoutMs / 1000}s waiting for ${what}`);
    await sleep(everyMs);
  }
}

// ---------------------------------------------------------------------------------------------------- the trader
const conn = new web3.Connection(RPC, "confirmed");
const trader = web3.Keypair.generate();
const other = web3.Keypair.generate();
const T = trader.publicKey.toBase58();

// Ed25519 over raw bytes with node:crypto (a PKCS#8 wrapper around the 32-byte seed), as a wallet's signMessage does
function signBytes(kp, msg) {
  const der = Buffer.concat([Buffer.from("302e020100300506032b657004220420", "hex"), Buffer.from(kp.secretKey.slice(0, 32))]);
  return crypto.sign(null, Buffer.from(msg), crypto.createPrivateKey({ key: der, format: "der", type: "pkcs8" }));
}
// exactly the page's orderBytes() and signingMessage() (serve_ui.html)
function orderBytes({ kind, market, side, qty }) {
  const b = new Uint8Array(48);
  const v = new DataView(b.buffer);
  v.setUint8(0, kind); v.setUint16(1, market, true); v.setUint8(3, side);
  v.setBigUint64(4, BigInt(qty), true);
  v.setBigInt64(40, BigInt(Math.floor(Date.now() / 1000)), true);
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
const hex = (b) => Buffer.from(b).toString("hex");

let challenge = 0;
const acctPath = () => `/account?trader=${T}&challenge_id=${challenge}`;
const account = () => ok(acctPath());

async function sendOrder({ kind, side = 0, qty = 0, signer = trader, nonce }) {
  const a = await account();
  const n = nonce ?? a.next_nonce;
  const order = orderBytes({ kind, market: BTC, side, qty });
  const message = signingMessage(a.account_hex, n, order);
  if (message.length !== 93) throw new Error(`the signing message is ${message.length} bytes, not 93`);
  const sig = signBytes(signer, message);
  return { nonce: n, ...(await api("/order", { trader: T, challenge_id: challenge, nonce: n, order: hex(order), sig: hex(sig) })) };
}

// a transaction the host built for the wallet: deserialize as the page does, sign, send through the local validator
async function walletSend(b64, label) {
  const tx = web3.Transaction.from(Buffer.from(b64, "base64"));
  check(tx.feePayer?.toBase58() === T && tx.signatures.length === 1 && tx.signatures[0].signature === null && tx.signatures[0].publicKey.toBase58() === T,
    `${label}: Transaction.from() reads a legacy transaction with the trader as fee payer and one empty signature slot`);
  tx.sign(trader);
  const sig = await conn.sendRawTransaction(tx.serialize());
  const bh = await conn.getLatestBlockhash();
  const res = await conn.confirmTransaction({ signature: sig, ...bh }, "confirmed");
  check(res.value.err === null, `${label}: confirmed on chain [${sig}]`);
  return sig;
}

const inSync = (a) => a.chain.in_sync && a.evaluator.unposted_batches === 0 && a.evaluator.queued_events === 0;
const lastSig = (a, prefix) => a.signatures.find((s) => s.label.startsWith(prefix))?.signature;

// buy, hold past the quick-trade window, move the price so the closed balance is above +8%, close
async function winningRound(phase) {
  const startPrice = Number((await stub("/state")).mids.BTC);
  const before = await account();
  const buy = await sendOrder({ kind: KIND_MARKET, side: 0, qty: QTY });
  check(buy.status === 200 && buy.json.accepted === true, `phase ${phase}: market buy 0.1 BTC accepted (nonce ${buy.nonce})`);
  const tBuy = Date.now();
  const open = await waitFor("the position and its journal on chain", async () => { const a = await account(); return a.evaluator.positions.length === 1 && inSync(a) && a.chain.seq > before.chain.seq ? a : null; }, 10_000);
  const secs = ((Date.now() - tBuy) / 1000).toFixed(1);
  check(true, `phase ${phase}: position visible and chain in sync after ${secs}s (within 10 s): qty ${open.evaluator.positions[0].qty}, entry ${open.evaluator.positions[0].avg_entry_e12}, seq ${open.chain.seq}`);
  const pj = lastSig(open, "post_journal");
  check(Boolean(pj), `phase ${phase}: post_journal of the fill [${pj}]`);
  log(`holding 50 s (the quick-trade window is 45 s) ...`);
  await sleep(50_000);
  const target = (startPrice * 1.024).toFixed(2);
  await stub(`/set?BTC=${target}`);
  log(`price moved ${startPrice} -> ${target}`);
  await sleep(2500);
  const close = await sendOrder({ kind: KIND_CLOSE });
  check(close.status === 200, `phase ${phase}: close accepted (nonce ${close.nonce})${close.status === 200 ? "" : " " + JSON.stringify(close.json)}`);
  const flat = await waitFor("flat and in sync", async () => { const a = await account(); return a.evaluator.positions.length === 0 && a.evaluator.flat && inSync(a) && a.chain.flat ? a : null; }, 15_000);
  const gain = flat.chain.balance_micro - SIZE;
  check(gain >= SIZE * 0.08, `phase ${phase}: flat, in sync at seq ${flat.chain.seq}; closed balance ${usd(flat.chain.balance_micro)} (${gain >= 0 ? "+" : ""}${usd(gain)}, target +${usd(SIZE * 0.08)}) [${lastSig(flat, "post_journal")}]`);
  return flat;
}

async function requestAndPass(phase) {
  const p = await ok(`/tx/request-advance?trader=${T}&challenge_id=${challenge}`);
  await walletSend(p.transaction_base64, `phase ${phase}: request_advance`);
  const d = await waitFor("the evaluator's decision", async () => { const r = await api("/pass", { trader: T, challenge_id: challenge }); return r.status === 200 ? r.json : null; }, 30_000, 2000);
  check(d.decision === "confirmed", `phase ${phase}: POST /pass -> ${d.decision}${d.reason ? ` (${d.reason})` : ""}`);
  return d;
}

// ---------------------------------------------------------------------------------------------------- the journey
async function main() {
  log(`trader ${T} (generated for this run, in memory only)`);
  startStub();
  let serve = startServe();
  const health = await waitFor("the host", async () => (await api("/health")).json, 30_000);
  check(health.ok === true && health.cluster === "localnet", `GET /health: cluster ${health.cluster}, lev ${health.lev_program}, vault ${health.vault_program}, evaluator ${health.evaluator}`);
  const markets = await waitFor("a BTC price", async () => { const m = await ok("/markets"); return m.markets.find((x) => x.symbol === "BTC")?.mid_e12 ? m : null; }, 10_000);
  check(true, `GET /markets: BTC mid ${markets.markets[0].mid_e12} (1e-12 USD) from the stub; ${markets.markets.filter((x) => !x.mid_e12).length} markets without a price`);

  log("== 1. faucet");
  const f = await ok("/faucet", { trader: T });
  let w = await ok(`/wallet?trader=${T}`);
  check(w.test_usdc_micro === 1_000_000_000 && w.sol_lamports >= 50_000_000, `POST /faucet [${f.signature}]; GET /wallet: ${usd(w.test_usdc_micro)} test USDC, ${w.sol_lamports / 1e9} SOL`);

  log("== 2. purchase");
  const tiers = await ok("/tiers");
  check(tiers.tiers.length === 10 && tiers.fee_bps === 40, `GET /tiers: ${tiers.tiers.length} sizes, fee ${tiers.fee_bps} bps`);
  const buy = await ok(`/tx/open-account?trader=${T}&tier=${TIER}`);
  challenge = buy.challenge_id;
  await walletSend(buy.transaction_base64, `open_account ($${buy.size_micro / 1e6} account, ${usd(buy.total_micro)} test USDC)`);
  w = await waitFor("the account in the wallet list", async () => { const x = await ok(`/wallet?trader=${T}`); return x.accounts.length === 1 ? x : null; }, 10_000);
  check(w.accounts[0].account === buy.account && w.accounts[0].size_micro === SIZE && w.test_usdc_micro === 1_000_000_000 - buy.total_micro, `GET /wallet lists account ${buy.account} (challenge ${challenge}); ${usd(w.test_usdc_micro)} test USDC left`);
  let a = await account();
  check(a.chain.seq === 0 && a.evaluator.seq === 0 && a.chain.in_sync && a.evaluator.phase === 1 && a.evaluator.status === "active", `GET /account: seq ${a.chain.seq}, in sync, phase ${a.evaluator.phase}, ${a.evaluator.status}`);

  log("== 3-4. phase 1: a signed market buy, the journal, the close above the target");
  await winningRound(1);

  log("== 5. phase 1: request_advance from the wallet, the evaluator's decision");
  await requestAndPass(1);
  a = await account();
  check(a.chain.phase === 2 && a.evaluator.phase === 2 && a.chain.pass_pending === 0 && !a.evaluator.frozen && a.chain.balance_micro === SIZE, `phase 2 on chain and in the evaluator; balance back to ${usd(a.chain.balance_micro)} [confirm_pass ${lastSig(a, "confirm_pass")}]`);

  log("== 6. phase 2: the same again, then the pass delay");
  await winningRound(2);
  const usdcBefore = (await ok(`/wallet?trader=${T}`)).test_usdc_micro;
  const d2 = await requestAndPass(2);
  const tConfirm = Date.now();
  a = await account();
  check(a.chain.pass_pending === 2 && a.chain.phase === 2 && a.evaluator.frozen, `the pass is confirmed and waits out the delay (pass_pending ${a.chain.pass_pending}, proposed at ${a.chain.pass_proposed_at}); note: ${d2.note}`);
  const early = await api("/finalize", { trader: T, challenge_id: challenge });
  check(early.status === 409 && /PassDelay|delay|0x17/i.test(early.json?.error ?? ""), `POST /finalize ${((Date.now() - tConfirm) / 1000).toFixed(0)} s after the confirmation is refused: HTTP ${early.status} ${String(early.json?.error).slice(0, 260)}`);
  a = await account();
  check(a.chain.pass_pending === 2 && a.chain.phase === 2 && a.evaluator.frozen && !a.evaluator.ended, "the refused finalize changed nothing (still phase 2, pass waiting, evaluator frozen, not ended)");
  log("waiting out the pass delay ...");
  const fin = await waitFor("finalize_pass", async () => { const r = await api("/finalize", { trader: T, challenge_id: challenge }); return r.status === 200 ? r.json : null; }, 180_000, 5000);
  const waited = (Date.now() - tConfirm) / 1000;
  check(waited >= 60 && fin.phase === 3 && typeof fin.claim === "string", `POST /finalize succeeds ${waited.toFixed(0)} s after the confirmation: phase ${fin.phase}, claim ${fin.claim} [${fin.signature}]`);
  a = await account();
  check(a.chain.phase === 3 && a.evaluator.phase === 3 && !a.evaluator.frozen && a.chain.pass_pending === 0 && a.chain.in_sync, "phase 3 on chain and in the evaluator, unfrozen, in sync");

  log("== 7. payout");
  const s = await ok("/settle", {});
  for (const x of s.signatures ?? []) log(`   ${x.label} [${x.signature}]`);
  const usdcAfter = (await ok(`/wallet?trader=${T}`)).test_usdc_micro;
  check(usdcAfter - usdcBefore === 200_000_000, `POST /settle: ${s.claims} claim, owed ${usd(s.owed_micro ?? 0)}; the trader's test USDC ${usd(usdcBefore)} -> ${usd(usdcAfter)} (+${usd(usdcAfter - usdcBefore)}, expected +200.000000)`);

  log("== 8. refusals (phase 3)");
  const forged = await sendOrder({ kind: KIND_MARKET, side: 0, qty: QTY, signer: other });
  check(forged.status === 422 && /BadSignature/.test(forged.json?.error ?? ""), `an order signed by another key: HTTP ${forged.status} ${forged.json?.error}`);
  a = await account();
  const used = a.next_nonce - 1;
  const reused = await sendOrder({ kind: KIND_MARKET, side: 0, qty: QTY, nonce: used });
  check(reused.status === 422 && /BadNonce/.test(reused.json?.error ?? ""), `a reused nonce (${used}): HTTP ${reused.status} ${reused.json?.error}`);
  await stub("/silent?on=1");
  await sleep(4500);
  const dark = await sendOrder({ kind: KIND_MARKET, side: 0, qty: QTY });
  check(dark.status === 503 && /no fresh price/.test(dark.json?.error ?? ""), `an order after 4.5 s without a price: HTTP ${dark.status} ${dark.json?.error}`);
  await stub("/silent?on=0");
  a = await account();
  check(a.evaluator.positions.length === 0 && a.next_nonce === used + 1, "none of the three refused orders left a position or used a nonce");

  log("== 9. recovery: the host is killed with a position open");
  await waitFor("a fresh price again", async () => (await ok("/markets")).markets[0].mid_e12, 10_000);
  const rb = await sendOrder({ kind: KIND_MARKET, side: 0, qty: QTY });
  check(rb.status === 200, `market buy accepted (nonce ${rb.nonce})`);
  const beforeKill = await waitFor("the position on chain", async () => { const x = await account(); return x.evaluator.positions.length === 1 && inSync(x) ? x : null; }, 10_000);
  stop(serve);
  await waitFor("the host to be gone", async () => { try { await fetch(`${HOST}/health`); return false; } catch { return true; } }, 10_000);
  log(`serve killed (SIGKILL) at seq ${beforeKill.evaluator.seq}, head ${beforeKill.evaluator.head.slice(0, 16)}…; starting it again`);
  await sleep(3000);
  serve = startServe();
  await waitFor("the host", async () => (await api("/health")).json?.ok, 30_000);
  const back = await account();
  check(back.evaluator.seq === beforeKill.evaluator.seq && back.evaluator.head === beforeKill.evaluator.head && back.chain.in_sync, `after the restart: seq ${back.evaluator.seq} and head ${back.evaluator.head.slice(0, 16)}… as before, in sync`);
  check(back.evaluator.positions.length === 1 && back.evaluator.positions[0].qty === beforeKill.evaluator.positions[0].qty && back.evaluator.positions[0].avg_entry_e12 === beforeKill.evaluator.positions[0].avg_entry_e12 && back.next_nonce === beforeKill.next_nonce, `the position is still there (qty ${back.evaluator.positions[0]?.qty}, entry ${back.evaluator.positions[0]?.avg_entry_e12}), next nonce ${back.next_nonce}`);
  await waitFor("a fresh price", async () => (await ok("/markets")).markets[0].mid_e12, 10_000);
  const rc = await sendOrder({ kind: KIND_CLOSE });
  check(rc.status === 200, `close accepted after the restart (nonce ${rc.nonce})${rc.status === 200 ? "" : " " + JSON.stringify(rc.json)}`);
  const cont = await waitFor("flat and in sync", async () => { const x = await account(); return x.evaluator.positions.length === 0 && inSync(x) && x.chain.seq > beforeKill.chain.seq ? x : null; }, 15_000);
  check(cont.evaluator.status === "active", `the journal continues: seq ${beforeKill.chain.seq} -> ${cont.chain.seq}, in sync, balance ${usd(cont.chain.balance_micro)} [${lastSig(cont, "post_journal")}]`);

  log("== 8d. a losing trade that breaks the static floor");
  const price = Number((await stub("/state")).mids.BTC);
  const lb = await sendOrder({ kind: KIND_MARKET, side: 0, qty: QTY });
  check(lb.status === 200, `market buy accepted (nonce ${lb.nonce})`);
  await waitFor("the position on chain", async () => { const x = await account(); return x.evaluator.positions.length === 1 && inSync(x) ? x : null; }, 10_000);
  const low = (price * 0.97).toFixed(2);
  await stub(`/set?BTC=${low}`);
  log(`price moved ${price} -> ${low}`);
  const dead = await waitFor("the failed account on chain", async () => { const x = await account(); return x.chain.status !== 0 && x.evaluator.status.startsWith("failed") && x.evaluator.unposted_batches === 0 ? x : null; }, 20_000);
  const rf = lastSig(dead, "report_fail");
  check(Boolean(rf) && dead.chain.in_sync, `the account shows failed: evaluator "${dead.evaluator.status}", chain status ${dead.chain.status}, balance ${usd(dead.chain.balance_micro)}, in sync [report_fail ${rf}]`);
  const after = await sendOrder({ kind: KIND_MARKET, side: 0, qty: QTY });
  check(after.status === 422, `an order on the failed account is refused: HTTP ${after.status} ${after.json?.error}`);

  log(`== result: ${checks - failed} of ${checks} checks passed${failed ? `, ${failed} FAILED` : ""}`);
}

main().then(() => { stopAll(); process.exit(failed ? 1 : 0); }, (e) => { log(`FAIL  the journey stopped: ${e.message}`); stopAll(); process.exit(1); });
