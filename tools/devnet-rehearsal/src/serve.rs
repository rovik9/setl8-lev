//! `serve`: the live evaluator host. One process that makes a purchased account tradeable end to end on a real cluster:
//!
//!   browser wallet signs an order (the 93-byte `SL8LEV|account|nonce|order` message)  ->  POST /order
//!   -> the reference evaluator (`crates/evaluator`) executes it against a real public price (GMX tickers or the Hyperliquid xyz oracle, per market)
//!   -> the drained journal batches are posted with `post_journal` / `report_fail` by the evaluator key
//!   -> the trader sends `request_advance` from the wallet, the evaluator answers with `confirm_pass` / `reject_pass`
//!   -> after the pass delay anyone may `finalize_pass` (the keeper pays), which queues the vault claim
//!   -> one vault heartbeat cycle pays the queued claims.
//!
//! DEVNET ONLY (or a local validator): the command inherits the driver's cluster guards. The keys are the throwaway keys of the
//! keys directory, used only to sign. Nothing here prints a key, a key path or the RPC URL.
//!
//! What is real and what is not: the transactions, the journal, the rule engine and the vault payout are the real programs. The price
//! is a real public price from each market's launch source, but the on-chain `PriceProof` is NOT a signed oracle update (the deployed
//! build checks its shape only). Good enough for a devnet product run, not for mainnet.
//!
//! Recovery: every input of an account's evaluator (samples, clock ticks, accepted orders, drains, pass decisions) is appended to
//! `<work>/live/<account>.jsonl`. On start the log is replayed; `Net::post` skips a batch the chain already holds and refuses to
//! continue if the chain head differs from the replayed history.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anchor_lang::solana_program::pubkey::Pubkey;
use base64::Engine as _;
use evaluator::codec::{IntentKind, OrderIntent, ORDER_LEN};
use evaluator::{AccountParams, Batch, BatchPolicy, ChainView, Evaluator, IntentVerifier, PassDecision, ReplayCheck, SignedIntent, Status};
use serde_json::{json, Value};
use setl8_lev_trading::constants::{PASS_CONFIRMED, PASS_REQUESTED};
use solana_message::Message;
use solana_transaction::Transaction;

use crate::cluster::{wall_now, ClusterKind};
use crate::ix;
use crate::live::{AcctRef, Ed25519Check, Net};
use crate::rehearsal::Rehearsal;
use crate::vaultview;

/// Default bind address (loopback only).
const DEFAULT_BIND: &str = "127.0.0.1:8797";
/// Price sources, one per market as the launch config says (decisions 55 and 56): GMX tickers for the markets of source 2,
/// the Hyperliquid `xyz` dex oracle price for the markets of source 4.
const DEFAULT_GMX_URL: &str = "https://arbitrum-api.gmxinfra.io";
const DEFAULT_HL_URL: &str = "https://api.hyperliquid.xyz/info";
const SOURCE_GMX_TICKERS: u8 = 2;
const SOURCE_HL_XYZ: u8 = 4;
/// Prices are fetched for this long after a page or an order last asked for them.
const DEMAND_SECS: i64 = 15;
/// A fetched price older than this is not fed to an evaluator.
const PRICE_FRESH_SECS: i64 = 3;
/// A market stays sampled this long after an order named it.
const WATCH_SECS: i64 = 120;
/// A `Meta` heartbeat for an account that holds positions (the backend decision: every 5 minutes).
const HEARTBEAT_SECS: i64 = 300;
/// After a failed post the account waits this long before the next attempt.
const RETRY_SECS: i64 = 10;
/// The core vault's `HeartbeatTooEarly` (its error enum, variant 27): `begin_heartbeat` inside the minimum gap between payout cycles.
const VAULT_HEARTBEAT_TOO_EARLY: u32 = 6027;
/// The core vault's `HEARTBEAT_MIN_GAP_SECS` (`constants/limits.rs`, fixed in the program): the minimum time between the starts of two
/// payout cycles. Used to refuse an early `Settle` before anything is sent.
const VAULT_HEARTBEAT_MIN_GAP_SECS: i64 = 432_000;
/// Largest request body the server reads.
const MAX_BODY: usize = 65_536;
/// Browser origins that may call this host (`SETL8_LIVE_ORIGINS`, comma separated): the web app and the trading terminal.
const DEFAULT_ORIGINS: &str = "http://127.0.0.1:3100,http://127.0.0.1:3102,http://localhost:3100,http://localhost:3102";
/// A candle answer is reused for this long.
const CANDLE_CACHE_SECS: i64 = 5;
/// Candles per answer.
const CANDLE_LIMIT: usize = 300;
/// The intervals `/candles` knows: (name, seconds). Both venues use the same names.
const CANDLE_INTERVALS: [(&str, i64); 6] = [("1m", 60), ("5m", 300), ("15m", 900), ("1h", 3600), ("4h", 14_400), ("1d", 86_400)];
/// Lighthouse (assertion-only guard instructions some wallets add to a transaction before signing): harmless, it can only make
/// the transaction fail. `/tx/send` ignores it like the compute-budget instructions.
const LIGHTHOUSE: Pubkey = anchor_lang::prelude::pubkey!("L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95");

const UI: &str = include_str!("serve_ui.html");

// ---------------------------------------------------------------------------------------------------- small helpers

fn hex(bytes: &[u8]) -> String {
    evaluator::codec::hex(bytes)
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    s.as_bytes().chunks(2).map(|p| Some(digit(p[0])? << 4 | digit(p[1])?)).collect()
}

/// The mid of a GMX ticker in 1e-12 USD: the mean of `min` and `max`, which are USD scaled by `10^(30 - token_decimals)`.
pub fn gmx_mid_e12(min: u128, max: u128, token_decimals: u32) -> Option<u64> {
    let mid = min.checked_add(max)? / 2;
    // usd = mid / 10^(30 - d)  =>  e12 = mid / 10^(18 - d)
    let v = if token_decimals <= 18 { mid / 10u128.checked_pow(18 - token_decimals)? } else { mid.checked_mul(10u128.checked_pow(token_decimals - 18)?)? };
    u64::try_from(v).ok().filter(|x| *x > 0)
}

/// GMX `/tokens` (`{"tokens": [{symbol, address, decimals}]}`, or the bare list): token decimals by lower-case address. The join
/// with the tickers is by ADDRESS: a symbol is only a label there.
pub fn gmx_token_decimals(tokens: &Value) -> BTreeMap<String, u32> {
    let list = tokens.get("tokens").and_then(Value::as_array).or_else(|| tokens.as_array()).cloned().unwrap_or_default();
    list.iter()
        .filter_map(|t| Some((t.get("address")?.as_str()?.to_ascii_lowercase(), u32::try_from(t.get("decimals")?.as_u64()?).ok()?)))
        .collect()
}

/// The mid of `symbol` from GMX `/prices/tickers` (a list of `{tokenSymbol, tokenAddress, minPrice, maxPrice}`, prices as decimal
/// strings). `Err` says why there is no price.
pub fn gmx_price(decimals: &BTreeMap<String, u32>, tickers: &Value, symbol: &str) -> Result<u64, &'static str> {
    let rows: Vec<&Value> = tickers.as_array().map(|a| a.iter().filter(|e| e.get("tokenSymbol").and_then(Value::as_str) == Some(symbol)).collect()).unwrap_or_default();
    let row = match rows.as_slice() {
        [] => return Err("not on the venue (GMX tickers do not list this symbol)"),
        [one] => *one,
        _ => return Err("ambiguous on the venue (GMX tickers list this symbol more than once)"),
    };
    let dec = row.get("tokenAddress").and_then(Value::as_str).and_then(|a| decimals.get(&a.to_ascii_lowercase())).copied().ok_or("the GMX token list has no decimals for this token")?;
    let side = |k: &str| row.get(k).and_then(Value::as_str).and_then(|x| x.parse::<u128>().ok());
    side("minPrice").zip(side("maxPrice")).and_then(|(lo, hi)| gmx_mid_e12(lo, hi, dec)).ok_or("the GMX ticker carries no usable price")
}

/// The price of `symbol` (spelled as the dex spells it, `xyz:AAPL`) from Hyperliquid `metaAndAssetCtxs` with `dex: "xyz"`:
/// `[ {universe: [{name}]}, [ {oraclePx, ..} ] ]`, the two lists in step. Decision 50: the deployer's `oraclePx` only, never the book
/// mid or `markPx`.
pub fn hl_xyz_price(v: &Value, symbol: &str) -> Result<u64, &'static str> {
    let names = v.pointer("/0/universe").and_then(Value::as_array).ok_or("the Hyperliquid answer has no universe")?;
    let i = names.iter().position(|n| n.get("name").and_then(Value::as_str) == Some(symbol)).ok_or("not on the venue (the Hyperliquid xyz dex does not list this symbol)")?;
    if names.get(i).and_then(|n| n.get("isDelisted")).and_then(Value::as_bool) == Some(true) {
        return Err("delisted on the venue");
    }
    v.pointer(&format!("/1/{i}/oraclePx")).and_then(Value::as_str).and_then(parse_e12).ok_or("the venue gives no oracle price for this market")
}

/// A decimal price string (`"104123.5"`) as 1e-12 USD. No floats. `None` for anything that is not a positive decimal.
pub fn parse_e12(s: &str) -> Option<u64> {
    let s = s.trim();
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty() || !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut frac12: String = frac.chars().take(12).collect();
    while frac12.len() < 12 {
        frac12.push('0');
    }
    let v = int.parse::<u64>().ok()?.checked_mul(1_000_000_000_000)?.checked_add(frac12.parse::<u64>().ok()?)?;
    (v > 0).then_some(v)
}

/// GMX `/prices/candles` (`{"candles": [[open time s, open, high, low, close], ..]}`, newest first) as ascending candles.
pub fn gmx_candles(v: &Value) -> Vec<Value> {
    let mut out: Vec<(i64, Value)> = v
        .get("candles")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let f = |i: usize| r.get(i).and_then(Value::as_f64).filter(|x| x.is_finite() && *x > 0.0);
                    let t = r.get(0).and_then(Value::as_i64)?;
                    Some((t, json!({"time": t, "open": f(1)?, "high": f(2)?, "low": f(3)?, "close": f(4)?})))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|c| c.0);
    out.dedup_by_key(|c| c.0);
    out.into_iter().map(|c| c.1).collect()
}

/// Hyperliquid `candleSnapshot` (`[{t: open time ms, o, h, l, c: decimal strings}, ..]`) as ascending candles.
pub fn hl_candles(v: &Value) -> Vec<Value> {
    let mut out: Vec<(i64, Value)> = v
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let f = |k: &str| r.get(k).and_then(Value::as_str).and_then(|x| x.parse::<f64>().ok()).filter(|x| x.is_finite() && *x > 0.0);
                    let t = r.get("t").and_then(Value::as_i64)? / 1000;
                    Some((t, json!({"time": t, "open": f("o")?, "high": f("h")?, "low": f("l")?, "close": f("c")?})))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|c| c.0);
    out.dedup_by_key(|c| c.0);
    out.into_iter().map(|c| c.1).collect()
}

/// Stub mode: `CANDLE_LIMIT` deterministic candles of `step` seconds ending in the candle that holds `now`, whose last close is the
/// stub price. A function of (mid, now's candle, step) only: no outbound call, no randomness.
pub fn stub_candles(mid_e12: u64, now: i64, step: i64) -> Vec<Value> {
    let last = now - now.rem_euclid(step);
    let mid = mid_e12 as f64 / 1e12;
    let level = |k: i64| {
        // k candles before the last close: a slow wave of at most 1.5% around the stub price, exactly the price at k = 0
        let x = k as f64;
        mid * (1.0 + 0.010 * (x / 23.0).sin() + 0.005 * (x / 5.0).sin())
    };
    let n = i64::try_from(CANDLE_LIMIT).unwrap_or(300);
    (0..n)
        .rev()
        .map(|k| {
            let (open, close) = (level(k + 1), level(k));
            let (hi, lo) = (open.max(close) * 1.0004, open.min(close) * 0.9996);
            json!({"time": last - k * step, "open": open, "high": hi, "low": lo, "close": close})
        })
        .collect()
}

/// Whether `/tx/send` may relay this signed transaction: every signature present, and, apart from compute-budget (and Lighthouse
/// assertion) instructions, exactly one instruction, which is this program's `open_account` or `request_advance`. `Ok` names it.
pub fn relayable(tx: &Transaction, lev: &Pubkey) -> Result<&'static str, String> {
    let n = usize::from(tx.message.header.num_required_signatures);
    if n == 0 || tx.signatures.len() != n || tx.signatures.iter().any(|s| s.as_ref().iter().all(|b| *b == 0)) {
        return Err("the transaction is not fully signed".into());
    }
    let allowed = [("open_account", ix::anchor_disc("open_account")), ("request_advance", ix::anchor_disc("request_advance"))];
    let mut found: Option<&'static str> = None;
    for ci in &tx.message.instructions {
        let program = tx.message.account_keys.get(usize::from(ci.program_id_index)).ok_or("the transaction names a program that is not in its account list")?;
        if *program == ix::COMPUTE_BUDGET || *program == LIGHTHOUSE {
            continue;
        }
        if program != lev {
            return Err(format!("this host relays only its own program's open_account and request_advance; the transaction calls {program}"));
        }
        let name = allowed.iter().find(|(_, d)| ci.data.starts_with(d)).map(|(n, _)| *n).ok_or("this host relays only open_account and request_advance; the transaction carries another instruction of the program")?;
        if found.replace(name).is_some() {
            return Err("the transaction carries more than one program instruction".into());
        }
    }
    found.ok_or_else(|| "the transaction carries no open_account or request_advance instruction".to_string())
}

// ---------------------------------------------------------------------------------------------------- one-click trading

/// The longest a one-click session may last (12 h).
pub const SESSION_MAX_SECS: i64 = 12 * 3600;

/// The text the trader's wallet signs to delegate order signing to a session key:
/// `SL8LEV-SESSION|<account base58>|<session public key base58>|<expiry unix seconds>`.
pub fn session_message(account: &Pubkey, session: &[u8; 32], expiry: i64) -> Vec<u8> {
    format!("SL8LEV-SESSION|{account}|{}|{expiry}", bs58::encode(session).into_string()).into_bytes()
}

/// A delegation the trader signed: orders signed by `key` are the trader's until `expiry` (compared with the ORDER's own
/// client time, so a replay of the log decides exactly as the live run did).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    pub key: [u8; 32],
    pub expiry: i64,
}

/// The account's verifier: the trader's own key, or a session key whose delegation is in the account log BEFORE the first order
/// that uses it. Sessions are shared with the `Host` (it adds them as their `sess` entries are applied, in log order).
#[derive(Clone, Default)]
pub struct SessionVerifier {
    pub sessions: std::sync::Arc<std::sync::Mutex<Vec<Session>>>,
}

/// The order's `client_time` from a signing message (`SL8LEV|` 7 + account 32 + `|` + nonce 4 + `|` + order 48; client time is
/// the order's last 8 bytes).
fn message_client_time(message: &[u8]) -> Option<i64> {
    let at = 7 + 32 + 1 + 4 + 1 + 40;
    Some(i64::from_le_bytes(message.get(at..at + 8)?.try_into().ok()?))
}

impl IntentVerifier for SessionVerifier {
    fn verify(&self, trader: &[u8; 32], message: &[u8], sig: &[u8; 64]) -> bool {
        if Ed25519Check.verify(trader, message, sig) {
            return true;
        }
        let Some(time) = message_client_time(message) else { return false };
        let sessions = self.sessions.lock().map(|s| s.clone()).unwrap_or_default();
        sessions.iter().any(|s| time <= s.expiry && Ed25519Check.verify(&s.key, message, sig))
    }
}

/// Checks a delegation: the trader's signature over `session_message`, and an expiry at most `SESSION_MAX_SECS` after `now`
/// (`now` = the time the delegation was first accepted, logged with it). The same check runs on replay.
pub fn check_delegation(account: &Pubkey, trader: &[u8; 32], session: &[u8; 32], expiry: i64, now: i64, sig: &[u8; 64]) -> Result<(), String> {
    if expiry <= now {
        return Err("the session has already expired".into());
    }
    if expiry > now + SESSION_MAX_SECS {
        return Err("a session may last at most 12 hours".into());
    }
    if session == trader {
        return Err("the session key must not be the wallet key".into());
    }
    if !Ed25519Check.verify(trader, &session_message(account, session, expiry), sig) {
        return Err("the delegation is not signed by this account's wallet".into());
    }
    Ok(())
}

/// Whether `origin` is one of the allowed browser origins (exact match, no wildcard).
pub fn origin_allowed<'a>(allowed: &'a [String], origin: Option<&str>) -> Option<&'a str> {
    let o = origin?;
    allowed.iter().find(|a| a.as_str() == o).map(String::as_str)
}

/// Fee bookkeeping between the batches of one account.
#[derive(Default)]
pub struct FeeBook {
    /// market -> fees charged on it while its position is open (the opening commission, holding fees), not yet attached to a trade.
    open: BTreeMap<u16, u64>,
    /// market -> index of the trade its last `Close` made, until the next `Fill` of that market: the commission of a close is
    /// journalled right AFTER its `Close` event, so it is added to that trade.
    after_close: BTreeMap<u16, usize>,
    pub total: u64,
}

/// The closed trades and the fees of one journal batch (journal events only): each `Close` becomes a trade carrying the fees
/// charged on its market while the position was open, and the commission of the close itself.
pub fn collect_trades(batch: &journal_types::JournalBatch, phase: u8, book: &mut FeeBook, trades: &mut Vec<Value>) {
    for (i, e) in batch.events.iter().enumerate() {
        match e {
            journal_types::JournalEvent::Fill { market, .. } => {
                book.after_close.remove(market);
            }
            journal_types::JournalEvent::Fee { market, amount, .. } => {
                book.total = book.total.saturating_add(*amount);
                match book.after_close.remove(market).and_then(|i| trades.get_mut(i)) {
                    Some(t) => {
                        let so_far = t.get("fees_micro").and_then(Value::as_u64).unwrap_or(0);
                        t["fees_micro"] = json!(so_far.saturating_add(*amount));
                    }
                    None => *book.open.entry(*market).or_insert(0) += *amount,
                }
            }
            journal_types::JournalEvent::Close { market, side, qty, entry_e12, exit_e12, time, timer_start, pnl, quick, credited, reason, intent_id, .. } => {
                let fees = book.open.remove(market).unwrap_or(0);
                book.after_close.insert(*market, trades.len());
                // the side of the POSITION that was closed
                let named = format!("{side:?}").to_ascii_lowercase();
                let long = match named.as_str() {
                    "long" | "buy" => true,
                    "short" | "sell" => false,
                    _ => (exit_e12 >= entry_e12) == (*pnl >= 0),
                };
                trades.push(json!({
                    "id": format!("{}-{i}", batch.first_seq),
                    "market": market,
                    "side": if long { "long" } else { "short" },
                    "qty": qty,
                    "entry_e12": entry_e12.to_string(),
                    "exit_e12": exit_e12.to_string(),
                    "pnl_micro": pnl,
                    "credited_micro": credited,
                    "fees_micro": fees,
                    "quick": quick,
                    "reason": format!("{reason:?}"),
                    "opened_at": timer_start,
                    "closed_at": time,
                    "phase": phase,
                    "intent_id": intent_id,
                }));
            }
            _ => {}
        }
    }
}

fn view_json(v: &ChainView) -> Value {
    json!({"seq": v.seq, "hash": hex(&v.journal_hash), "b": v.b, "flat": v.flat, "phase": v.phase})
}

fn view_from(v: &Value) -> Option<ChainView> {
    let hash: [u8; 32] = unhex(v.get("hash")?.as_str()?)?.try_into().ok()?;
    Some(ChainView { seq: v.get("seq")?.as_u64()?, journal_hash: hash, b: v.get("b")?.as_i64()?, flat: v.get("flat")?.as_bool()?, phase: u8::try_from(v.get("phase")?.as_u64()?).ok()? })
}

fn policy(heartbeat: bool) -> BatchPolicy {
    // legacy transactions only: `Net::post` sends without a lookup table
    BatchPolicy { allow_lookup_table: false, ..BatchPolicy::MAX }.with_heartbeat(heartbeat)
}

// ---------------------------------------------------------------------------------------------------- one account

struct Host {
    a: AcctRef,
    address: Pubkey,
    ev: Evaluator,
    log: PathBuf,
    /// Drained batches the chain does not hold yet, in order.
    unposted: Vec<Batch>,
    /// market -> the second until which it is sampled although no position or pending order names it.
    watch: BTreeMap<u16, i64>,
    last_post: i64,
    retry_at: i64,
    max_nonce: u32,
    error: Option<String>,
    /// The evaluator's answer to a requested pass that is not yet known to be both on chain and in the log. Set by a `pass` entry,
    /// cleared by the entry that completes it (`phase`, `confirmed`, `resolved`, `ended`). After a crash it is what `reconcile` finishes.
    decision: Option<PassDecision>,
    /// Signatures of this account's transactions sent by this process (newest last).
    sigs: Vec<(String, String)>,
    /// Closed trades, oldest first: one per `Close` event of the drained batches. Rebuilt by the replay of the log (every `d`
    /// entry drains the same batches again), so it needs no file of its own.
    trades: Vec<Value>,
    fees: FeeBook,
    /// The account's session keys (shared with its `SessionVerifier`).
    sessions: std::sync::Arc<std::sync::Mutex<Vec<Session>>>,
}

impl Host {
    fn append(&self, line: &Value) -> Result<(), String> {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.log).map_err(|e| format!("account log: {e}"))?;
        writeln!(f, "{line}").map_err(|e| format!("account log: {e}"))?;
        f.sync_data().map_err(|e| format!("account log: {e}"))
    }

    /// Applies one logged input to the evaluator (no chain access). `drain` entries move batches into `unposted`.
    fn apply(&mut self, e: &Value) -> Result<(), String> {
        let k = e.get("k").and_then(Value::as_str).unwrap_or("");
        let int = |name: &str| e.get(name).and_then(Value::as_i64).ok_or_else(|| format!("log entry {k}: no {name}"));
        match k {
            "s" => {
                let m = u16::try_from(int("m")?).map_err(|e| e.to_string())?;
                let mid = e.get("mid").and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok()).ok_or("log entry s: no mid")?;
                let _ = self.ev.on_sample_mid(m, int("sec")?, mid);
            }
            "t" => self.ev.tick(int("now")?),
            "o" => {
                let order: [u8; ORDER_LEN] = e.get("order").and_then(Value::as_str).and_then(unhex).and_then(|b| b.try_into().ok()).ok_or("log entry o: bad order")?;
                let sig: [u8; 64] = e.get("sig").and_then(Value::as_str).and_then(unhex).and_then(|b| b.try_into().ok()).ok_or("log entry o: bad sig")?;
                let nonce = u32::try_from(int("nonce")?).map_err(|e| e.to_string())?;
                let _ = self.ev.on_order(&SignedIntent { nonce, order, sig });
                self.max_nonce = self.max_nonce.max(nonce);
            }
            "d" => {
                let hb = e.get("hb").and_then(Value::as_bool).unwrap_or(false);
                let mut b = self.ev.drain_batches(&policy(hb));
                let phase = self.ev.phase();
                for batch in &b {
                    self.note_trades(batch, phase);
                }
                self.unposted.append(&mut b);
            }
            "pass" => {
                let view = e.get("view").and_then(view_from).ok_or("log entry pass: bad view")?;
                self.decision = Some(self.ev.request_pass(int("now")?, &view, ReplayCheck::Skipped));
            }
            "phase" => {
                let view = e.get("view").and_then(view_from).ok_or("log entry phase: bad view")?;
                self.ev.phase_started(view.phase, &view).map_err(|e| format!("phase_started: {e}"))?;
                self.decision = None;
            }
            "resolved" => {
                self.ev.pass_resolved().map_err(|e| format!("pass_resolved: {e}"))?;
                self.decision = None;
            }
            "ended" => {
                self.ev.end_externally().map_err(|e| format!("end_externally: {e}"))?;
                self.decision = None;
            }
            // a confirmed pass of phases 2 to 5 is on chain and waits out its delay: nothing changes in the evaluator
            "confirmed" => self.decision = None,
            "open" => {}
            "sess" => {
                let key: [u8; 32] = e.get("key").and_then(Value::as_str).and_then(unhex).and_then(|b| b.try_into().ok()).ok_or("log entry sess: bad key")?;
                let sig: [u8; 64] = e.get("sig").and_then(Value::as_str).and_then(unhex).and_then(|b| b.try_into().ok()).ok_or("log entry sess: bad sig")?;
                let (expiry, now) = (int("expiry")?, int("now")?);
                check_delegation(&self.address, &self.a.trader.to_bytes(), &key, expiry, now, &sig).map_err(|e| format!("log entry sess: {e}"))?;
                if let Ok(mut s) = self.sessions.lock() {
                    s.push(Session { key, expiry });
                }
            }
            other => return Err(format!("unknown log entry {other}")),
        }
        Ok(())
    }

    /// Collects the closed trades and the fees of one drained batch.
    fn note_trades(&mut self, b: &Batch, phase: u8) {
        collect_trades(&b.batch, phase, &mut self.fees, &mut self.trades);
    }

    /// Applies and logs (the log is written first for `d`: a drain must never be lost once its batches may be on chain).
    fn record(&mut self, e: Value) -> Result<(), String> {
        self.append(&e)?;
        self.apply(&e)
    }
}

// ---------------------------------------------------------------------------------------------------- the server

struct Server {
    hosts: BTreeMap<String, Host>,
    dir: PathBuf,
    agent: ureq::Agent,
    /// `SETL8_LIVE_PRICE_URL`: ONE endpoint answering a POST with `{"SYMBOL": "price"}` for every market (the selftest's price stub).
    /// When it is set the real sources are not used.
    price_stub: Option<String>,
    gmx_url: String,
    hl_url: String,
    /// GMX token decimals by lower-case token address (fetched once).
    gmx_decimals: BTreeMap<String, u32>,
    /// market -> why the last fetch of its source gave no price.
    no_price: BTreeMap<u16, &'static str>,
    /// market -> (mid in 1e-12 USD, the second it was fetched).
    mids: BTreeMap<u16, (u64, i64)>,
    price_tried_at: i64,
    demand_until: i64,
    mock_proofs: bool,
    web3_js: Option<PathBuf>,
    /// Payout claims queued through this process: `[claim address, trader]`.
    claims: Vec<(Pubkey, Pubkey)>,
    /// Seconds without a post after which an account with a position posts a `Meta` heartbeat (`HEARTBEAT_SECS`; the selftest shortens it).
    heartbeat_secs: i64,
    /// Browser origins allowed by CORS (`SETL8_LIVE_ORIGINS`).
    origins: Vec<String>,
    /// (market, interval) -> (the second it was fetched, the answer).
    candles: BTreeMap<(u16, String), (i64, Value)>,
    /// TEST HOOK, local validator only (`SETL8_LIVE_CRASH_AFTER`): the process exits at this point, before the log line that would
    /// record it: `decision` (the pass decision is logged, nothing sent), `confirm_pass`, `reject_pass`, `finalize_pass` (the
    /// transaction landed).
    crash_after: Option<String>,
}

type Reply = Result<Value, (u16, String)>;

fn bad<T>(msg: impl Into<String>) -> Result<T, (u16, String)> {
    Err((400, msg.into()))
}

fn chain_err(e: String) -> (u16, String) {
    (502, e)
}

impl Server {
    /// The selftest's crash hook (never set on devnet: `serve_command` refuses it there).
    fn crash_point(&self, at: &str) {
        if self.crash_after.as_deref() == Some(at) {
            eprintln!("serve: SETL8_LIVE_CRASH_AFTER={at}: exiting here (test hook)");
            std::process::exit(86);
        }
    }

    fn claims_path(&self) -> PathBuf {
        self.dir.join("claims.json")
    }

    fn load_claims(&mut self) {
        let Ok(text) = std::fs::read_to_string(self.claims_path()) else { return };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { return };
        for c in v.as_array().cloned().unwrap_or_default() {
            let (Some(claim), Some(trader)) = (c.get(0).and_then(Value::as_str).and_then(|s| s.parse().ok()), c.get(1).and_then(Value::as_str).and_then(|s| s.parse().ok())) else { continue };
            self.claims.push((claim, trader));
        }
    }

    fn save_claims(&self) {
        let v: Vec<Value> = self.claims.iter().map(|(c, t)| json!([c.to_string(), t.to_string()])).collect();
        let _ = std::fs::write(self.claims_path(), Value::Array(v).to_string());
    }

    /// The second of the newest price held (0 when none).
    fn newest_price(&self) -> i64 {
        self.mids.values().map(|x| x.1).max().unwrap_or(0)
    }

    /// The price sources the loaded accounts need right now (their positions, pending orders and watched markets), or every source
    /// while a page or an order has asked for prices in the last `DEMAND_SECS`.
    fn wanted_sources(&self, r: &Rehearsal, now: i64) -> BTreeSet<u8> {
        let source_of = |m: u16| r.launch.markets.iter().find(|x| x.args.market_id == m).map(|x| x.source);
        if now <= self.demand_until {
            return r.launch.markets.iter().map(|x| x.source).collect();
        }
        let mut out = BTreeSet::new();
        for h in self.hosts.values() {
            let markets = h.ev.positions().keys().copied().chain(h.ev.pending().iter().map(|p| p.intent.market)).chain(h.watch.keys().copied());
            out.extend(markets.filter_map(source_of));
        }
        out
    }

    fn refresh_mids(&mut self, r: &Rehearsal, now: i64) {
        if now - self.price_tried_at < 1 {
            return;
        }
        let wanted = self.wanted_sources(r, now);
        if wanted.is_empty() {
            return;
        }
        self.price_tried_at = now;
        if let Some(url) = self.price_stub.clone() {
            let Ok(resp) = self.agent.post(&url).send_json(json!({"type": "allMids"})) else { return };
            let Ok(v) = resp.into_json::<Value>() else { return };
            for m in &r.launch.markets {
                if let Some(p) = v.get(&m.symbol).and_then(Value::as_str).and_then(parse_e12) {
                    self.mids.insert(m.args.market_id, (p, now));
                }
            }
            return;
        }
        if wanted.contains(&SOURCE_GMX_TICKERS) {
            self.refresh_gmx(r, now);
        }
        if wanted.contains(&SOURCE_HL_XYZ) {
            self.refresh_hl_xyz(r, now);
        }
    }

    fn set_price(&mut self, market: u16, price: Result<u64, &'static str>, now: i64) {
        match price {
            Ok(p) => {
                self.mids.insert(market, (p, now));
                self.no_price.remove(&market);
            }
            Err(why) => {
                self.no_price.insert(market, why);
            }
        }
    }

    /// GMX tickers: `minPrice` / `maxPrice` are integers scaled by `10^(30 - token decimals)`; the mid is their mean.
    fn refresh_gmx(&mut self, r: &Rehearsal, now: i64) {
        let wanted: Vec<(u16, String)> = r.launch.markets.iter().filter(|m| m.source == SOURCE_GMX_TICKERS).map(|m| (m.args.market_id, m.symbol.clone())).collect();
        if self.gmx_decimals.is_empty() {
            if let Some(v) = self.agent.get(&format!("{}/tokens", self.gmx_url)).call().ok().and_then(|resp| resp.into_json::<Value>().ok()) {
                self.gmx_decimals = gmx_token_decimals(&v);
            }
        }
        let tickers = self.agent.get(&format!("{}/prices/tickers", self.gmx_url)).call().ok().and_then(|resp| resp.into_json::<Value>().ok()).filter(Value::is_array);
        for (id, symbol) in wanted {
            let price = match &tickers {
                Some(t) => gmx_price(&self.gmx_decimals, t, &symbol),
                None => Err("the price source did not answer (GMX)"),
            };
            self.set_price(id, price, now);
        }
    }

    /// Hyperliquid `xyz` dex oracle prices (`metaAndAssetCtxs`).
    fn refresh_hl_xyz(&mut self, r: &Rehearsal, now: i64) {
        let wanted: Vec<(u16, String)> = r.launch.markets.iter().filter(|m| m.source == SOURCE_HL_XYZ).map(|m| (m.args.market_id, m.symbol.clone())).collect();
        let answer = self.agent.post(&self.hl_url).send_json(json!({"type": "metaAndAssetCtxs", "dex": "xyz"})).ok().and_then(|resp| resp.into_json::<Value>().ok());
        for (id, symbol) in wanted {
            let price = match &answer {
                Some(v) => hl_xyz_price(v, &symbol),
                None => Err("the price source did not answer (Hyperliquid)"),
            };
            self.set_price(id, price, now);
        }
    }

    fn fresh_mid(&self, m: u16, now: i64) -> Option<u64> {
        self.mids.get(&m).filter(|x| now - x.1 <= PRICE_FRESH_SECS).map(|x| x.0)
    }

    /// Loads (or creates) the evaluator of an account and replays its log.
    fn open(&mut self, r: &mut Rehearsal, trader: Pubkey, challenge_id: u64) -> Result<String, String> {
        let address = r.ids.acct(&trader, challenge_id);
        let key = address.to_string();
        if self.hosts.contains_key(&key) {
            return Ok(key);
        }
        let on = r.trading_account(&trader, challenge_id)?;
        let log = self.dir.join(format!("{key}.jsonl"));
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<Value> = text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).map_err(|e| format!("account log: {e}"))).collect::<Result<_, _>>()?;
        let header = match lines.first() {
            Some(h) => h.clone(),
            None => {
                if on.seq != 0 {
                    return Err(format!("this account already has journal history (seq {}) that this server did not write, so its evaluator cannot be rebuilt here", on.seq));
                }
                if on.status != 0 {
                    return Err("this account is not active".into());
                }
                let tier = r.launch.tiers().iter().position(|t| t.0 == on.size_s).ok_or("the account size is not a tier of the launch rule set")?;
                json!({"k": "open", "trader": trader.to_string(), "challenge_id": challenge_id, "phase": on.phase, "tier": tier, "opened_time": on.created_at})
            }
        };
        let field = |n: &str| header.get(n).and_then(Value::as_i64).ok_or_else(|| format!("account log header: no {n}"));
        let params = AccountParams {
            account: address.to_bytes(),
            trader: trader.to_bytes(),
            challenge_id,
            size_micro: i64::try_from(on.size_s).map_err(|e| e.to_string())?,
            phase: u8::try_from(field("phase")?).map_err(|e| e.to_string())?,
            tier_index: u8::try_from(field("tier")?).map_err(|e| e.to_string())?,
            opened_time: field("opened_time")?,
        };
        let mut rules = r.launch.rules_cfg(self.mock_proofs);
        rules.ruleset_version = on.ruleset_version;
        let verifier = SessionVerifier::default();
        let sessions = verifier.sessions.clone();
        let ev = Evaluator::new(rules, params, Box::new(verifier)).map_err(|e| format!("evaluator config: {e:?}"))?;
        let a = AcctRef { name: format!("live-{}", &key[..key.len().min(8)]), trader, challenge_id };
        let mut h = Host { a, address, ev, log, unposted: Vec::new(), watch: BTreeMap::new(), last_post: wall_now(), retry_at: 0, max_nonce: 0, error: None, decision: None, sigs: Vec::new(), trades: Vec::new(), fees: FeeBook::default(), sessions };
        if lines.is_empty() {
            h.append(&header)?;
        }
        for e in lines.iter().skip(1) {
            h.apply(e)?;
        }
        // what the replay drained is either on chain already (skipped by `post`) or still owed to it
        if self.flush(r, &mut h) {
            // a pass decision or a finalize the last run did not finish writing down
            if let Err(e) = self.reconcile(r, &mut h) {
                h.error = Some(e);
            }
        }
        self.hosts.insert(key.clone(), h);
        Ok(key)
    }

    /// Posts the drained batches in order. `false` when one could not be posted (it stays first in the queue).
    fn flush(&mut self, r: &mut Rehearsal, h: &mut Host) -> bool {
        while let Some(b) = h.unposted.first().cloned() {
            let before = r.st.sigs.len();
            match r.post(&h.a, &b) {
                Ok(()) => {
                    if let Some(s) = r.st.sigs.get(before) {
                        h.sigs.push((s.label.clone(), s.sig.clone()));
                    }
                    h.unposted.remove(0);
                    h.last_post = wall_now();
                    h.error = None;
                }
                Err(e) => {
                    h.error = Some(e);
                    h.retry_at = wall_now() + RETRY_SECS;
                    return false;
                }
            }
        }
        // the driver keeps every signature in memory and rewrites its state file on each send: keep it short
        if r.st.sigs.len() > 400 {
            let cut = r.st.sigs.len() - 200;
            r.st.sigs.drain(..cut);
        }
        true
    }

    /// One evaluator step of an account: fresh samples for the markets it cares about, the clock, the drain, the posts.
    fn step(&mut self, r: &mut Rehearsal, h: &mut Host, now: i64) {
        if now < h.retry_at || !self.flush(r, h) {
            return;
        }
        if let Some(f) = h.ev.fault() {
            h.error = Some(format!("the evaluator stopped with an internal fault: {f:?}"));
            return;
        }
        if h.ev.is_ended() {
            return;
        }
        let mut interest: BTreeSet<u16> = h.ev.positions().keys().copied().collect();
        interest.extend(h.ev.pending().iter().map(|p| p.intent.market));
        h.watch.retain(|_, until| *until >= now);
        interest.extend(h.watch.keys().copied());
        if interest.is_empty() && h.ev.queued_events() == 0 {
            return;
        }
        if now < h.ev.clock() {
            return;
        }
        for m in interest {
            if let Some(mid) = self.fresh_mid(m, now) {
                if h.ev.on_sample_mid(m, now, mid).is_ok() {
                    if let Err(e) = h.append(&json!({"k": "s", "m": m, "sec": now, "mid": mid.to_string()})) {
                        h.error = Some(e);
                        return;
                    }
                }
            }
        }
        if now > h.ev.clock() {
            if let Err(e) = h.record(json!({"k": "t", "now": now})) {
                h.error = Some(e);
                return;
            }
        }
        let hb = !h.ev.positions().is_empty() && now - h.last_post >= self.heartbeat_secs;
        if h.ev.queued_events() > 0 || hb {
            if let Err(e) = h.record(json!({"k": "d", "hb": hb})) {
                h.error = Some(e);
                return;
            }
            self.flush(r, h);
        }
    }

    fn cycle(&mut self, r: &mut Rehearsal) {
        let now = wall_now();
        self.refresh_mids(r, now);
        let keys: Vec<String> = self.hosts.keys().cloned().collect();
        for k in keys {
            if let Some(mut h) = self.hosts.remove(&k) {
                self.step(r, &mut h, now);
                self.hosts.insert(k, h);
            }
        }
    }

    // ------------------------------------------------------------------------------------------------ views

    fn markets_json(&self, r: &Rehearsal, now: i64) -> Value {
        let rules = r.launch.rules_cfg(self.mock_proofs);
        let list: Vec<Value> = r
            .launch
            .markets
            .iter()
            .map(|m| {
                let id = m.args.market_id;
                let cfg = rules.market(id);
                let p = &m.args.params;
                let windows: Vec<(u16, u16)> = p.sessions.iter().map(|x| (x.start_min, x.end_min)).collect();
                let in_session = journal_types::in_session(&windows, p.session_count, now);
                let mid = self.fresh_mid(id, now);
                // why a market cannot be traded right now, or "live"
                let state = match (mid, in_session) {
                    (Some(_), true) => "live".to_string(),
                    (Some(_), false) => "closed session (the source still shows its last price; the evaluator refuses orders outside the market's session)".to_string(),
                    (None, _) => {
                        let why = self.no_price.get(&id).copied().unwrap_or(if self.price_stub.is_some() { "the price stub has no price for this symbol" } else { "no price fetched yet" });
                        if in_session { why.to_string() } else { format!("closed session; {why}") }
                    }
                };
                json!({
                    "id": id,
                    "symbol": m.symbol,
                    "class": m.args.class,
                    "source": m.source,
                    "qty_step": cfg.map(|c| c.qty_step),
                    "qty_min": cfg.map(|c| c.qty_min),
                    "leverage": cfg.and_then(|c| rules.leverage(c.class)),
                    "mid_e12": mid.map(|p| p.to_string()),
                    "in_session": in_session,
                    "state": state,
                })
            })
            .collect();
        json!({"markets": list, "price_age_secs": now - self.newest_price(), "price_source": "GMX tickers (crypto, metals, oil, SPY, QQQ) and the Hyperliquid xyz oracle price (JP225, KR200, stocks): public prices, not signed oracle updates"})
    }

    fn account_json(&self, r: &Rehearsal, h: &Host, now: i64) -> Result<Value, String> {
        let on = r.trading_account(&h.a.trader, h.a.challenge_id)?;
        let st = h.ev.state();
        let symbol = |m: u16| r.launch.markets.iter().find(|x| x.args.market_id == m).map(|x| x.symbol.clone()).unwrap_or_default();
        let positions: Vec<Value> = h
            .ev
            .positions()
            .iter()
            .map(|(m, p)| {
                let mid = self.fresh_mid(*m, now);
                let upnl = mid.map(|mid| (i128::from(mid) - i128::from(p.p.avg_entry_e12)) * i128::from(p.p.qty) / 1_000_000_000_000).and_then(|v| i64::try_from(v).ok());
                json!({"market": m, "symbol": symbol(*m), "qty": p.p.qty, "avg_entry_e12": p.p.avg_entry_e12.to_string(), "opened_at": p.p.opened_at, "sl_e12": p.sl.to_string(), "tp_e12": p.tp.to_string(), "mid_e12": mid.map(|x| x.to_string()), "indicative_pnl_micro": upnl})
            })
            .collect();
        let pending: Vec<Value> = h.ev.pending().iter().map(|p| json!({"nonce": p.nonce, "market": p.intent.market, "kind": p.intent.kind as u8, "side": p.intent.side, "qty": p.intent.qty, "price_e12": p.intent.price_e12.to_string()})).collect();
        let refusals: Vec<Value> = h.ev.refusals().iter().rev().take(10).map(|x| json!({"time": x.time, "nonce": x.nonce, "reason": format!("{:?}", x.reason)})).collect();
        let status = match h.ev.status() {
            Status::Active => "active".to_string(),
            Status::Failed(why) => format!("failed: {why:?}"),
        };
        Ok(json!({
            "account": h.address.to_string(),
            "account_hex": hex(&h.address.to_bytes()),
            "trader": h.a.trader.to_string(),
            "challenge_id": h.a.challenge_id,
            "next_nonce": h.max_nonce.saturating_add(1),
            "server_time": now,
            "evaluator": {
                "status": status,
                "phase": h.ev.phase(),
                "size_micro": st.size_micro,
                "balance_micro": st.b,
                "static_floor_moved": st.latch,
                "tight_mode": st.tight_on,
                "tight_floor_micro": st.l_level,
                "quick_tally_micro": st.q_tally,
                "quick_headroom_micro": h.ev.quick_headroom(),
                "lock_until": st.lock_until,
                "flat": st.flat,
                "seq": h.ev.seq(),
                "head": hex(&h.ev.head()),
                "trades_closed": h.ev.trades_closed(),
                "frozen": h.ev.is_frozen(),
                "ended": h.ev.is_ended(),
                "queued_events": h.ev.queued_events(),
                "unposted_batches": h.unposted.len(),
                "positions": positions,
                "pending_orders": pending,
                "recent_refusals": refusals,
            },
            "chain": {
                "seq": on.seq,
                "head": hex(&on.journal_hash),
                "balance_micro": on.b,
                "phase": on.phase,
                "status": on.status,
                "flat": on.flat == 1,
                "pass_pending": on.pass_pending,
                "pass_requested_at": on.pass_requested_at,
                "pass_proposed_at": on.pass_proposed_at,
                "held": on.held == 1,
                "next_request_id": on.next_request_id,
                "in_sync": on.seq == h.ev.seq() && on.journal_hash == h.ev.head(),
            },
            "error": h.error,
            "signatures": h.sigs.iter().rev().take(25).map(|(l, s)| json!({"label": l, "signature": s})).collect::<Vec<_>>(),
        }))
    }

    /// `GET /candles?market=<id>&interval=<1m|5m|15m|1h|4h|1d>`: the market's candles from its own launch source, oldest first.
    fn candles_json(&mut self, r: &Rehearsal, q: &BTreeMap<String, String>, now: i64) -> Reply {
        let Some(m) = q.get("market").and_then(|s| s.parse::<u16>().ok()).and_then(|id| r.launch.markets.iter().find(|x| x.args.market_id == id)) else { return bad("market: the id of a launch market is required") };
        let id = m.args.market_id;
        let Some((interval, step)) = q.get("interval").and_then(|i| CANDLE_INTERVALS.iter().find(|x| x.0 == i)).copied() else { return bad("interval: one of 1m, 5m, 15m, 1h, 4h, 1d") };
        let key = (id, interval.to_string());
        if let Some((at, v)) = self.candles.get(&key) {
            if now - at < CANDLE_CACHE_SECS {
                return Ok(v.clone());
            }
        }
        let wrap = |candles: Vec<Value>| json!({"market": id, "symbol": m.symbol, "interval": interval, "candles": candles});
        let fetched: Result<Vec<Value>, String> = if self.price_stub.is_some() {
            self.demand_until = now + DEMAND_SECS;
            self.refresh_mids(r, now);
            self.mids.get(&id).map(|x| stub_candles(x.0, now, step)).ok_or_else(|| "the price stub has no price for this symbol".to_string())
        } else if m.source == SOURCE_GMX_TICKERS {
            let url = format!("{}/prices/candles?tokenSymbol={}&period={interval}&limit={CANDLE_LIMIT}", self.gmx_url, m.symbol);
            self.agent.get(&url).call().map_err(|_| "the candle source did not answer (GMX)".to_string()).and_then(|resp| resp.into_json::<Value>().map_err(|_| "the candle source sent no JSON (GMX)".to_string())).map(|v| gmx_candles(&v))
        } else if m.source == SOURCE_HL_XYZ {
            let span = step.saturating_mul(i64::try_from(CANDLE_LIMIT).unwrap_or(300));
            let body = json!({"type": "candleSnapshot", "req": {"coin": m.symbol, "interval": interval, "startTime": (now - span) * 1000, "endTime": now * 1000}});
            self.agent.post(&self.hl_url).send_json(body).map_err(|_| "the candle source did not answer (Hyperliquid)".to_string()).and_then(|resp| resp.into_json::<Value>().map_err(|_| "the candle source sent no JSON (Hyperliquid)".to_string())).map(|v| hl_candles(&v))
        } else {
            Err("this market's source has no candles".to_string())
        };
        match fetched {
            Ok(c) if !c.is_empty() => {
                let v = wrap(c);
                self.candles.insert(key, (now, v.clone()));
                Ok(v)
            }
            // the venue failed or sent nothing usable: the last answer if there is one
            other => match self.candles.get(&key) {
                Some((_, v)) => Ok(v.clone()),
                None => Err((502, other.err().unwrap_or_else(|| "the candle source returned no candles for this market".to_string()))),
            },
        }
    }

    /// `GET /trades`: the account's closed trades (oldest first) and their totals.
    fn trades_json(&self, r: &Rehearsal, h: &Host) -> Value {
        let symbol = |m: u64| r.launch.markets.iter().find(|x| u64::from(x.args.market_id) == m).map(|x| x.symbol.clone()).unwrap_or_default();
        let trades: Vec<Value> = h
            .trades
            .iter()
            .map(|t| {
                let mut t = t.clone();
                let sym = symbol(t.get("market").and_then(Value::as_u64).unwrap_or(u64::MAX));
                if let Some(o) = t.as_object_mut() {
                    o.insert("symbol".into(), json!(sym));
                }
                t
            })
            .collect();
        let credited = |t: &Value| t.get("credited_micro").and_then(Value::as_i64).unwrap_or(0);
        let wins = trades.iter().filter(|t| credited(t) > 0).count();
        let losses = trades.iter().filter(|t| credited(t) < 0).count();
        let total: i64 = trades.iter().map(credited).sum();
        json!({
            "account": h.address.to_string(),
            "trades": trades,
            "summary": {"closed": h.trades.len(), "wins": wins, "losses": losses, "credited_micro": total, "fees_micro": h.fees.total},
        })
    }

    /// `POST /session {trader, challenge_id, session (base58 public key), expiry, sig (hex, the wallet's signature over
    /// session_message)}`: one-click trading. The delegation is logged BEFORE it is used, so a replay accepts the same orders.
    fn session(&mut self, r: &mut Rehearsal, body: &Value) -> Reply {
        let (trader, id) = Self::target(&BTreeMap::new(), body)?;
        let Some(key) = body.get("session").and_then(Value::as_str).and_then(|s| bs58::decode(s).into_vec().ok()).and_then(|b| <[u8; 32]>::try_from(b).ok()) else { return bad("session: a base58 public key is required") };
        let Some(expiry) = body.get("expiry").and_then(Value::as_i64) else { return bad("expiry: unix seconds are required") };
        let Some(sig) = body.get("sig").and_then(Value::as_str).and_then(unhex).and_then(|b| <[u8; 64]>::try_from(b).ok()) else { return bad("sig: 64 bytes of hex are required") };
        let now = wall_now();
        self.with_host(r, trader, id, |_, _, h| {
            check_delegation(&h.address, &trader.to_bytes(), &key, expiry, now, &sig).map_err(|e| (400, e))?;
            h.record(json!({"k": "sess", "key": hex(&key), "expiry": expiry, "now": now, "sig": hex(&sig)})).map_err(|e| (500, e))?;
            Ok(json!({"session": bs58::encode(key).into_string(), "expiry": expiry, "note": "orders signed by this key are accepted until the expiry; they are not accepted by the public verifier (setl8-verify checks the wallet key only)"}))
        })
    }

    /// `POST /tx/send {transaction_base64}`: relays a wallet-signed `open_account` or `request_advance` through this host's RPC,
    /// so the browser needs no RPC endpoint. Nothing else is relayed.
    fn tx_send(&mut self, r: &mut Rehearsal, body: &Value) -> Reply {
        let Some(bytes) = body.get("transaction_base64").and_then(Value::as_str).and_then(|s| base64::engine::general_purpose::STANDARD.decode(s.trim()).ok()) else { return bad("transaction_base64: a base64 transaction is required") };
        let Ok(tx) = bincode::deserialize::<Transaction>(&bytes) else { return bad("the bytes are not a legacy transaction") };
        let instruction = relayable(&tx, &r.ids.lev).map_err(|e| (400, e))?;
        let signature = r.c.send_raw(&bytes).map_err(|e| {
            // a refused preflight is the trader's answer (not enough funds, the program's own error), not a gateway fault
            let code = if e.data.is_some() { 409 } else { 502 };
            let logs = e.data.as_ref().and_then(|d| d.get("logs")).and_then(Value::as_array).and_then(|l| l.iter().rev().filter_map(Value::as_str).find(|x| x.contains("Error") || x.contains("failed"))).unwrap_or("");
            (code, format!("the transaction was refused: {}{}{logs}", e.message, if logs.is_empty() { "" } else { " | " }))
        })?;
        Ok(json!({"signature": signature, "instruction": instruction}))
    }

    /// `GET /vault`: the payout vault as a page needs it (read only).
    fn vault_json(&mut self, r: &mut Rehearsal) -> Reply {
        let vs = r.vault_view().map_err(chain_err)?;
        let vs_key = r.vault_state();
        let (usdc, usdt) = (r.usdc(), r.usdt());
        let (pool_c, pool_t) = (r.ids.pool(&vs_key, &usdc), r.ids.pool(&vs_key, &usdt));
        let now = r.c.now().map_err(|e| chain_err(e.to_string()))?;
        let next = if vs.cycle_started_at == 0 { now } else { vs.cycle_started_at.saturating_add(VAULT_HEARTBEAT_MIN_GAP_SECS) };
        let mut known: Vec<Value> = Vec::new();
        for (claim, trader) in &self.claims {
            if let Some(c) = r.c.account(claim).map_err(|e| chain_err(e.to_string()))?.and_then(|a| vaultview::parse_claim(&a.data)) {
                known.push(json!({"claim": claim.to_string(), "trader": trader.to_string(), "request_id": c.request_id, "owed_micro": c.owed}));
            }
        }
        Ok(json!({
            "vault_program": r.ids.vault.to_string(),
            "vault_state": vs_key.to_string(),
            "currency": "test USDC / test USDT (devnet)",
            "pools": [
                {"symbol": "USDC", "mint": usdc.to_string(), "pool": pool_c.to_string(), "balance_micro": r.token_balance(&pool_c), "floor_micro": vs.usdc_floor},
                {"symbol": "USDT", "mint": usdt.to_string(), "pool": pool_t.to_string(), "balance_micro": r.token_balance(&pool_t), "floor_micro": vs.usdt_floor},
            ],
            "open_claims_count": vs.open_claims_count,
            "open_claims_total_micro": vs.open_claims_total,
            "cycle_id": vs.cycle_id,
            "cycle_active": vs.cycle_active,
            "last_cycle_started_at": vs.cycle_started_at,
            "next_cycle_allowed_at": next,
            "min_gap_secs": VAULT_HEARTBEAT_MIN_GAP_SECS,
            "cluster_time": now,
            "host_claims": known,
        }))
    }

    // ------------------------------------------------------------------------------------------------ actions

    fn target(q: &BTreeMap<String, String>, body: &Value) -> Result<(Pubkey, u64), (u16, String)> {
        let get = |n: &str| body.get(n).and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|x| x.to_string()))).or_else(|| q.get(n).cloned());
        let Some(trader) = get("trader").and_then(|s| s.parse::<Pubkey>().ok()) else { return bad("trader: a base58 wallet address is required") };
        let Some(id) = get("challenge_id").and_then(|s| s.parse::<u64>().ok()) else { return bad("challenge_id: a number is required") };
        Ok((trader, id))
    }

    fn with_host<T>(&mut self, r: &mut Rehearsal, trader: Pubkey, id: u64, f: impl FnOnce(&mut Server, &mut Rehearsal, &mut Host) -> Result<T, (u16, String)>) -> Result<T, (u16, String)> {
        let key = self.open(r, trader, id).map_err(|e| (409, e))?;
        let mut h = self.hosts.remove(&key).ok_or((500, "account vanished".to_string()))?;
        let out = f(self, r, &mut h);
        self.hosts.insert(key, h);
        out
    }

    fn order(&mut self, r: &mut Rehearsal, body: &Value) -> Reply {
        let (trader, id) = Self::target(&BTreeMap::new(), body)?;
        let Some(order) = body.get("order").and_then(Value::as_str).and_then(unhex).and_then(|b| <[u8; ORDER_LEN]>::try_from(b).ok()) else { return bad("order: 48 bytes of hex are required") };
        let Some(sig) = body.get("sig").and_then(Value::as_str).and_then(unhex).and_then(|b| <[u8; 64]>::try_from(b).ok()) else { return bad("sig: 64 bytes of hex are required") };
        let Some(nonce) = body.get("nonce").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()) else { return bad("nonce: a number is required") };
        let Some(intent) = OrderIntent::from_bytes(&order) else { return bad("the order bytes do not decode") };
        let now = wall_now();
        self.demand_until = now + DEMAND_SECS;
        self.refresh_mids(r, now);
        let mid = self.fresh_mid(intent.market, now);
        self.with_host(r, trader, id, |_, _, h| {
            if !h.unposted.is_empty() {
                return Err((503, "the journal is behind the chain (a post is being retried); try again in a few seconds".into()));
            }
            let immediate = matches!(intent.kind, IntentKind::Market | IntentKind::Close);
            if immediate && mid.is_none() {
                return Err((503, "no fresh price for this market right now; the order was not accepted".into()));
            }
            if now >= h.ev.clock() {
                if let Some(mid) = mid {
                    if h.ev.on_sample_mid(intent.market, now, mid).is_ok() {
                        h.append(&json!({"k": "s", "m": intent.market, "sec": now, "mid": mid.to_string()})).map_err(|e| (500, e))?;
                    }
                }
            }
            let s = SignedIntent { nonce, order, sig };
            match h.ev.on_order(&s) {
                Ok(()) => {
                    h.append(&json!({"k": "o", "nonce": nonce, "order": hex(&order), "sig": hex(&sig)})).map_err(|e| (500, e))?;
                    h.max_nonce = h.max_nonce.max(nonce);
                    h.watch.insert(intent.market, now + WATCH_SECS);
                    Ok(json!({"accepted": true, "nonce": nonce, "evaluator_second": h.ev.clock(), "note": "accepted; it executes when its second closes and is then posted on chain"}))
                }
                Err(why) => Err((422, format!("the evaluator refused the order: {why:?}"))),
            }
        })
    }

    /// The wallet as the purchase needs it: its SOL, its test USDC, its challenge counter and the accounts it already owns.
    fn wallet(&mut self, r: &mut Rehearsal, q: &BTreeMap<String, String>) -> Reply {
        let Some(trader) = q.get("trader").and_then(|s| s.parse::<Pubkey>().ok()) else { return bad("trader: a base58 wallet address is required") };
        let profile = r.wallet_profile(&trader).map_err(chain_err)?;
        let next = profile.as_ref().map_or(0, |p| p.next_challenge_id);
        let mut accounts = Vec::new();
        // the newest eight purchases are enough for the page
        for id in next.saturating_sub(8)..next {
            if let Ok(a) = r.trading_account(&trader, id) {
                accounts.push(json!({"challenge_id": id, "account": r.ids.acct(&trader, id).to_string(), "size_micro": a.size_s, "phase": a.phase, "status": a.status, "seq": a.seq, "balance_micro": a.b}));
            }
        }
        Ok(json!({
            "trader": trader.to_string(),
            "sol_lamports": r.c.balance(&trader).unwrap_or(0),
            "test_usdc_micro": r.token_balance(&ix::ata(&trader, &r.usdc())),
            "test_usdc_mint": r.usdc().to_string(),
            "next_challenge_id": next,
            "active_accounts": profile.as_ref().map_or(0, |p| p.active_count),
            "banned": profile.as_ref().is_some_and(|p| p.banned == 1),
            "accounts": accounts,
        }))
    }

    /// The account sizes on sale (`size`, `price`, the fee on top), from the rule set on chain.
    fn tiers(&mut self, r: &mut Rehearsal) -> Reply {
        let cfg = r.config().map_err(chain_err)?;
        let rs = r.ruleset(cfg.current_ruleset).map_err(chain_err)?;
        let tiers: Vec<Value> = r
            .launch
            .tiers()
            .iter()
            .enumerate()
            .map(|(i, (size, cost))| {
                let fee = engine::swap_fee_micro(*cost, rs.fee_bps).unwrap_or(0);
                json!({"tier": i, "size_micro": size, "price_micro": cost, "fee_micro": fee, "total_micro": cost.saturating_add(fee)})
            })
            .collect();
        Ok(json!({"ruleset_version": cfg.current_ruleset, "fee_bps": rs.fee_bps, "tiers": tiers, "currency": "test USDC (devnet)"}))
    }

    /// Devnet faucet for a trader wallet: its test-USDC token account (the keeper pays the rent), 1,000 test USDC from the test
    /// mint, and 0.05 SOL from the keeper when the wallet holds less than that. Test tokens only: the keeper is the mint authority.
    fn faucet(&mut self, r: &mut Rehearsal, body: &Value) -> Reply {
        let Some(trader) = body.get("trader").and_then(Value::as_str).and_then(|s| s.parse::<Pubkey>().ok()) else { return bad("trader: a base58 wallet address is required") };
        let keeper = r.keys.pubkey("keeper");
        let usdc = r.usdc();
        let ata = ix::ata(&trader, &usdc);
        if r.token_balance(&ata) >= 5_000_000_000 {
            return Err((409, "this wallet already holds 5,000 test USDC or more".into()));
        }
        let mut ixs = vec![ix::create_ata_idempotent(&keeper, &trader, &usdc), ix::mint_to(&usdc, &ata, &keeper, 1_000_000_000)];
        if r.c.balance(&trader).unwrap_or(0) < 50_000_000 {
            ixs.push(anchor_lang::solana_program::system_instruction::transfer(&keeper, &trader, 50_000_000));
        }
        let sent = r.send("live faucet (test USDC)", &ixs, "keeper", &[], false).map_err(|e| (502, e.text))?;
        Ok(json!({"signature": sent.info.signature, "test_usdc_micro": r.token_balance(&ata), "sol_lamports": r.c.balance(&trader).unwrap_or(0)}))
    }

    /// The unsigned `open_account` transaction (the purchase) for the trader's wallet: the trader pays the price and the fee in test USDC.
    fn open_account_tx(&mut self, r: &mut Rehearsal, q: &BTreeMap<String, String>) -> Reply {
        let Some(trader) = q.get("trader").and_then(|s| s.parse::<Pubkey>().ok()) else { return bad("trader: a base58 wallet address is required") };
        let Some(tier) = q.get("tier").and_then(|s| s.parse::<u8>().ok()) else { return bad("tier: a number is required") };
        let tiers = r.launch.tiers();
        let Some((size, cost)) = tiers.get(usize::from(tier)).copied() else { return bad("no such tier") };
        let cfg = r.config().map_err(chain_err)?;
        let rs = r.ruleset(cfg.current_ruleset).map_err(chain_err)?;
        let fee = engine::swap_fee_micro(cost, rs.fee_bps).map_err(|e| (500, format!("{e:?}")))?;
        let next = r.wallet_profile(&trader).map_err(chain_err)?.map_or(0, |p| p.next_challenge_id);
        let (vs, usdc) = (r.vault_state(), r.usdc());
        let pay = ix::Pay { vault_state: vs, trader_token: ix::ata(&trader, &usdc), mint: usdc, pool: r.ids.pool(&vs, &usdc), vault_sl8_token: ix::ata(&r.keys.pubkey("vault-admin-sl8"), &usdc), fee_token: ix::ata(&r.fee_wallet(), &usdc) };
        if r.token_balance(&pay.trader_token) < cost.saturating_add(fee) {
            return Err((409, "the wallet does not hold enough test USDC for this size: use the faucet first".into()));
        }
        let ixs = [ix::compute_budget_limit(400_000), ix::open_account(&r.ids, &trader, cfg.current_ruleset, next, &pay, tier)];
        let bh = r.c.latest_blockhash().map_err(|e| chain_err(e.to_string()))?;
        let tx = Transaction::new_unsigned(Message::new_with_blockhash(&ixs, Some(&trader), &bh));
        let bytes = bincode::serialize(&tx).map_err(|e| (500, e.to_string()))?;
        Ok(json!({
            "transaction_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
            "instruction": "open_account",
            "challenge_id": next,
            "account": r.ids.acct(&trader, next).to_string(),
            "size_micro": size,
            "price_micro": cost,
            "fee_micro": fee,
            "total_micro": cost.saturating_add(fee),
        }))
    }

    /// The unsigned `request_advance` transaction for the trader's wallet (fee payer: the trader).
    fn request_advance_tx(&mut self, r: &mut Rehearsal, q: &BTreeMap<String, String>) -> Reply {
        let (trader, id) = Self::target(q, &Value::Null)?;
        let ixn = ix::request_advance(&r.ids, &trader, id);
        let bh = r.c.latest_blockhash().map_err(|e| chain_err(e.to_string()))?;
        let tx = Transaction::new_unsigned(Message::new_with_blockhash(&[ixn], Some(&trader), &bh));
        let bytes = bincode::serialize(&tx).map_err(|e| (500, e.to_string()))?;
        Ok(json!({"transaction_base64": base64::engine::general_purpose::STANDARD.encode(bytes), "instruction": "request_advance", "fee_payer": trader.to_string()}))
    }

    /// Brings the evaluator and its log in line with the chain after a pass step that may have been cut short (the process died
    /// between a transaction landing and its log line), and finishes a pass decision that was taken but not sent. Idempotent: it
    /// decides from what the chain holds now. `Ok(Some(..))` describes a pass decision it completed.
    fn reconcile(&mut self, r: &mut Rehearsal, h: &mut Host) -> Result<Option<Value>, String> {
        let (trader, id) = (h.a.trader, h.a.challenge_id);
        let on = r.trading_account(&trader, id)?;
        if let Some(dec) = h.decision {
            let now = wall_now().max(h.ev.clock());
            let before = r.st.sigs.len();
            let out = match dec {
                PassDecision::Confirm => {
                    if on.pass_pending == PASS_REQUESTED {
                        r.confirm_pass(&h.a, now + 1)?;
                        self.crash_point("confirm_pass");
                    }
                    let after = r.trading_account(&trader, id)?;
                    let ev_phase = h.ev.phase();
                    if after.status != 0 {
                        h.record(json!({"k": "ended"}))?;
                        json!({"decision": "ended", "note": "the account ended on chain while the pass was open"})
                    } else if after.pass_pending == PASS_CONFIRMED {
                        h.record(json!({"k": "confirmed"}))?;
                        json!({"decision": "confirmed", "note": "the pass waits out the pass delay; then press Finalize"})
                    } else if after.pass_pending == 0 && after.phase > ev_phase {
                        // phase 1: the confirmation starts phase 2 at once (later phases get here only when a finalize already landed)
                        let fresh = ChainView { seq: after.seq, journal_hash: after.journal_hash, b: after.b, flat: true, phase: after.phase };
                        h.record(json!({"k": "phase", "view": view_json(&fresh)}))?;
                        self.note_claims(r, &trader, id, after.next_request_id);
                        let note = if ev_phase == 1 { "phase 1 pays nothing; phase 2 has started" } else { "the next phase has started" };
                        json!({"decision": "confirmed", "phase": after.phase, "note": note})
                    } else if after.pass_pending == 0 {
                        // the trader withdrew the request (`cancel_pass`) before the answer landed
                        h.record(json!({"k": "resolved"}))?;
                        json!({"decision": "withdrawn", "note": "the pass request is no longer on chain; trading is open again"})
                    } else {
                        return Err(format!("confirm_pass was sent but the account still shows pass state {}", after.pass_pending));
                    }
                }
                PassDecision::Reject(why) => {
                    if on.pass_pending == PASS_REQUESTED {
                        r.reject_pass(&h.a, now + 1, why as u8)?;
                        self.crash_point("reject_pass");
                    }
                    h.record(json!({"k": "resolved"}))?;
                    json!({"decision": "rejected", "reason": crate::live::reject_name(why)})
                }
            };
            if let Some(s) = r.st.sigs.get(before) {
                h.sigs.push((s.label.clone(), s.sig.clone()));
            }
            return Ok(Some(out));
        }
        // no decision is open, but the evaluator still waits on a confirmed pass: did `finalize_pass` (or an ending) land without its log line?
        if h.ev.is_frozen() && !h.ev.is_ended() {
            if on.status != 0 {
                h.record(json!({"k": "ended"}))?;
            } else if on.pass_pending == 0 && on.phase > h.ev.phase() {
                let fresh = ChainView { seq: on.seq, journal_hash: on.journal_hash, b: on.b, flat: true, phase: on.phase };
                h.record(json!({"k": "phase", "view": view_json(&fresh)}))?;
                self.note_claims(r, &trader, id, on.next_request_id);
            }
        }
        Ok(None)
    }

    /// Remembers the payout claims of an account that exist on chain (the newest two request ids), so `Settle` pays them even when
    /// the finalize that queued them was not written down.
    fn note_claims(&mut self, r: &Rehearsal, trader: &Pubkey, id: u64, next_request_id: u64) {
        let vts = r.ids.vault_trader_state(trader, id);
        let mut changed = false;
        for request in next_request_id.saturating_sub(2)..=next_request_id {
            let claim = r.ids.claim(&vts, request);
            if !self.claims.iter().any(|c| c.0 == claim) && r.exists(&claim) {
                self.claims.push((claim, *trader));
                changed = true;
            }
        }
        if changed {
            self.save_claims();
        }
    }

    /// After the trader's `request_advance` landed: the evaluator decides, then `confirm_pass` or `reject_pass`.
    fn pass(&mut self, r: &mut Rehearsal, body: &Value) -> Reply {
        let (trader, id) = Self::target(&BTreeMap::new(), body)?;
        self.with_host(r, trader, id, |srv, r, h| {
            if !srv.flush(r, h) || h.ev.queued_events() > 0 {
                return Err((503, "the journal is not fully posted yet; try again in a few seconds".into()));
            }
            if h.decision.is_none() {
                let on = r.trading_account(&trader, id).map_err(chain_err)?;
                match on.pass_pending {
                    PASS_REQUESTED => {}
                    PASS_CONFIRMED => return Ok(json!({"decision": "already confirmed", "pass_proposed_at": on.pass_proposed_at})),
                    _ => return Err((409, "no pass is requested on chain: send request_advance from the wallet first".into())),
                }
                let view = r.view(&h.a).map_err(chain_err)?;
                let now = wall_now().max(h.ev.clock());
                // the decision is in the log before anything is sent: a crash from here on is finished by `reconcile`
                h.append(&json!({"k": "pass", "now": now, "view": view_json(&view)})).map_err(|e| (500, e))?;
                h.decision = Some(h.ev.request_pass(now, &view, ReplayCheck::Skipped));
                srv.crash_point("decision");
            }
            match srv.reconcile(r, h).map_err(chain_err)? {
                Some(out) => Ok(out),
                None => Err((500, "the pass decision was not completed".into())),
            }
        })
    }

    /// `finalize_pass` once the delay has elapsed (permissionless; the keeper pays). Queues the vault claim and starts the next phase.
    fn finalize(&mut self, r: &mut Rehearsal, body: &Value) -> Reply {
        let (trader, id) = Self::target(&BTreeMap::new(), body)?;
        let claim = self.with_host(r, trader, id, |srv, r, h| {
            // first finish whatever an earlier run left half done (it may turn out the finalize already landed)
            srv.reconcile(r, h).map_err(chain_err)?;
            let on = r.trading_account(&trader, id).map_err(chain_err)?;
            if on.pass_pending != PASS_CONFIRMED {
                return Err((409, "there is no confirmed pass waiting on this account (if a finalize had already landed, the account is now up to date: reload it)".into()));
            }
            let evaluator = r.keys.pubkey("evaluator");
            // the vault's activity clock is refreshed first (a throttled or refused touch is not an error here)
            let touch = ix::touch_activity(&r.ids, &evaluator, &trader, id);
            let _ = r.send(&format!("touch_activity {}", h.a.name), &[touch], "evaluator", &[], false);
            let vs = r.vault_state();
            let ixn = ix::finalize_pass(&r.ids, &r.keys.pubkey("keeper"), &trader, id, on.next_request_id, &vs);
            let sent = r.send(&format!("finalize_pass {}", h.a.name), &[ixn], "keeper", &[], false).map_err(|e| (if e.code.is_some() { 409 } else { 502 }, e.text))?;
            srv.crash_point("finalize_pass");
            h.sigs.push(("finalize_pass".into(), sent.info.signature.clone()));
            let after = r.trading_account(&trader, id).map_err(chain_err)?;
            if after.status == 0 && after.phase > on.phase {
                let fresh = ChainView { seq: after.seq, journal_hash: after.journal_hash, b: after.b, flat: true, phase: after.phase };
                h.record(json!({"k": "phase", "view": view_json(&fresh)})).map_err(|e| (500, e))?;
            } else {
                h.record(json!({"k": "ended"})).map_err(|e| (500, e))?;
            }
            let vts = r.ids.vault_trader_state(&trader, id);
            Ok((r.ids.claim(&vts, on.next_request_id), sent.info.signature, after.phase))
        })?;
        let exists = r.exists(&claim.0);
        if exists && !self.claims.iter().any(|c| c.0 == claim.0) {
            self.claims.push((claim.0, trader));
            self.save_claims();
        }
        Ok(json!({"signature": claim.1, "phase": claim.2, "claim": exists.then(|| claim.0.to_string()), "note": "the payout is queued in the vault; a heartbeat cycle (Settle) pays it"}))
    }

    /// One vault heartbeat cycle for the claims queued through this process: reconcile, begin, settle, finalize (all permissionless).
    fn settle(&mut self, r: &mut Rehearsal) -> Reply {
        let keeper = r.keys.pubkey("keeper");
        let (usdc, usdt) = (r.usdc(), r.usdt());
        let vs_key = r.vault_state();
        let (pool_c, pool_t) = (r.ids.pool(&vs_key, &usdc), r.ids.pool(&vs_key, &usdt));
        let mut open: Vec<(Pubkey, Pubkey, u64)> = Vec::new();
        for (claim, trader) in &self.claims {
            if let Some(c) = r.c.account(claim).map_err(|e| chain_err(e.to_string()))?.and_then(|a| vaultview::parse_claim(&a.data)) {
                open.push((*claim, *trader, c.owed));
            }
        }
        if open.is_empty() {
            self.claims.clear();
            self.save_claims();
            return Ok(json!({"paid": 0, "note": "no open claim was queued through this server"}));
        }
        // inside the vault's gap between two cycle starts nothing is sent at all (no token account, no top-up, no reconcile)
        let vs_pre = r.vault_view().map_err(chain_err)?;
        if !vs_pre.cycle_active && vs_pre.cycle_started_at != 0 {
            let earliest = vs_pre.cycle_started_at.saturating_add(VAULT_HEARTBEAT_MIN_GAP_SECS);
            let now = r.c.now().map_err(|e| chain_err(e.to_string()))?;
            if now < earliest {
                return Err((409, format!("the vault's payout cycle cannot start yet: the minimum gap since its last cycle (5 days on chain) has not elapsed (the next cycle may start at unix second {earliest}, cluster time now {now}). No transaction was sent; the {} queued claim(s) stay recorded and are paid by the next cycle.", open.len())));
            }
        }
        let send = |r: &mut Rehearsal, label: &str, ixs: &[anchor_lang::solana_program::instruction::Instruction]| r.send(label, ixs, "keeper", &[], false).map(|s| s.info.signature).map_err(|e| (if e.code.is_some() { 409 } else { 502 }, e.text));
        let mut sigs: Vec<Value> = Vec::new();
        for (_, trader, _) in &open {
            for mint in [&usdc, &usdt] {
                if !r.exists(&ix::ata(trader, mint)) {
                    send(r, "create_ata trader", &[ix::create_ata_idempotent(&keeper, trader, mint)])?;
                }
            }
        }
        let vs0 = r.vault_view().map_err(chain_err)?;
        // devnet only: the keeper is the test mint's authority; a short pool is topped up so the queue is paid in full
        let short = crate::payout::pool_shortfall(vs0.open_claims_total, r.token_balance(&pool_c), r.token_balance(&pool_t));
        if short > 0 {
            let mint = ix::mint_to(&usdc, &pool_c, &keeper, short);
            sigs.push(json!({"label": "mint_to pool (test tokens)", "signature": send(r, "mint_to pool (live payout shortfall)", &[mint])?}));
        }
        if !vs0.cycle_active {
            let reconcile = ix::reconcile_product(&r.ids, &keeper);
            sigs.push(json!({"label": "reconcile_product", "signature": send(r, "reconcile_product", &[reconcile])?}));
            let begin = ix::begin_heartbeat(&r.ids, &keeper, &vs_key, &pool_c, &pool_t);
            // the vault allows one payout cycle per `HEARTBEAT_MIN_GAP_SECS` (5 days): too early is not a failure of this host, and
            // nothing was started (the claims stay queued on chain and in claims.json)
            let began = r.send("begin_heartbeat", &[begin], "keeper", &[], false).map(|s| s.info.signature).map_err(|e| match e.code {
                Some(VAULT_HEARTBEAT_TOO_EARLY) => (409, format!("the vault's payout cycle cannot start yet: the minimum gap since its last cycle (5 days on chain) has not elapsed. Nothing was paid and nothing was started; the {} queued claim(s) stay recorded and are paid by the next cycle. [vault error {VAULT_HEARTBEAT_TOO_EARLY} HeartbeatTooEarly]", open.len())),
                Some(_) => (409, e.text),
                None => (502, e.text),
            })?;
            sigs.push(json!({"label": "begin_heartbeat", "signature": began}));
        }
        let triples: Vec<[Pubkey; 3]> = open.iter().map(|(claim, trader, _)| [*claim, ix::ata(trader, &usdc), ix::ata(trader, &usdt)]).collect();
        for batch in crate::payout::batches(&triples) {
            let ixs = [ix::compute_budget_limit(400_000), ix::settle_claims(&r.ids, &keeper, &vs_key, &usdc, &usdt, &pool_c, &pool_t, &batch)];
            sigs.push(json!({"label": "settle_claims", "signature": send(r, "settle_claims (live)", &ixs)?}));
        }
        let finalize = ix::finalize_heartbeat(&r.ids, &keeper, &vs_key, &pool_c, &pool_t);
        sigs.push(json!({"label": "finalize_heartbeat", "signature": send(r, "finalize_heartbeat", &[finalize])?}));
        let owed: u64 = open.iter().map(|x| x.2).sum();
        self.claims.retain(|(claim, _)| r.exists(claim));
        self.save_claims();
        Ok(json!({"claims": open.len(), "owed_micro": owed, "still_open": self.claims.len(), "signatures": sigs}))
    }

    // ------------------------------------------------------------------------------------------------ routing

    fn route(&mut self, r: &mut Rehearsal, req: &Req) -> (u16, &'static str, Vec<u8>) {
        let json_body = || serde_json::from_slice::<Value>(&req.body).unwrap_or(Value::Null);
        let now = wall_now();
        let reply: Reply = match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") => return (200, "text/html; charset=utf-8", UI.as_bytes().to_vec()),
            ("GET", "/web3.js") => {
                return match self.web3_js.as_ref().and_then(|p| std::fs::read(p).ok()) {
                    Some(b) => (200, "application/javascript", b),
                    None => (404, "text/plain", b"web3.js is not configured (SETL8_LIVE_WEB3_JS)".to_vec()),
                };
            }
            ("GET", "/health") => Ok(json!({"ok": true, "cluster": r.st.cluster, "genesis": r.st.genesis, "lev_program": r.ids.lev.to_string(), "vault_program": r.ids.vault.to_string(), "evaluator": r.keys.pubkey("evaluator").to_string(), "accounts_loaded": self.hosts.len(), "price_age_secs": now - self.newest_price()})),
            ("GET", "/markets") => {
                self.demand_until = now + DEMAND_SECS;
                self.refresh_mids(r, now);
                Ok(self.markets_json(r, now))
            }
            ("GET", "/account") => Self::target(&req.query, &Value::Null).and_then(|(t, id)| self.with_host(r, t, id, |srv, r, h| srv.account_json(r, h, now).map_err(chain_err))),
            ("GET", "/tx/request-advance") => self.request_advance_tx(r, &req.query),
            ("GET", "/tx/open-account") => self.open_account_tx(r, &req.query),
            ("GET", "/wallet") => self.wallet(r, &req.query),
            ("GET", "/tiers") => self.tiers(r),
            ("GET", "/candles") => self.candles_json(r, &req.query, now),
            ("GET", "/trades") => Self::target(&req.query, &Value::Null).and_then(|(t, id)| self.with_host(r, t, id, |srv, r, h| Ok(srv.trades_json(r, h)))),
            ("GET", "/vault") => self.vault_json(r),
            ("POST", "/tx/send") => self.tx_send(r, &json_body()),
            ("POST", "/session") => self.session(r, &json_body()),
            ("POST", "/faucet") => self.faucet(r, &json_body()),
            ("POST", "/order") => self.order(r, &json_body()),
            ("POST", "/pass") => self.pass(r, &json_body()),
            ("POST", "/finalize") => self.finalize(r, &json_body()),
            ("POST", "/settle") => self.settle(r),
            _ => Err((404, "not found".into())),
        };
        match reply {
            Ok(v) => (200, "application/json", v.to_string().into_bytes()),
            Err((code, msg)) => (code, "application/json", json!({"error": msg}).to_string().into_bytes()),
        }
    }
}

// ---------------------------------------------------------------------------------------------------- http

struct Req {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    body: Vec<u8>,
    /// The request's `Origin` header (a browser page of another origin sends one).
    origin: Option<String>,
}

/// The value of a request header (names are case-insensitive).
fn header_value(head: &str, name: &str) -> Option<String> {
    head.split("\r\n").skip(1).filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string())
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn parse_head(head: &str) -> Option<(String, String, BTreeMap<String, String>, usize)> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let mut len = 0usize;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().ok()?;
            }
        }
    }
    let (path, q) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let query = q.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Some((method, path.to_string(), query, len))
}

fn read_request(s: &mut TcpStream) -> Option<Req> {
    s.set_nonblocking(false).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = find(&buf, b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_BODY {
            return None;
        }
        let n = s.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let (method, path, query, len) = parse_head(&head)?;
    let origin = header_value(&head, "origin");
    if len > MAX_BODY {
        return None;
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    Some(Req { method, path, query, body, origin })
}

/// `cors`: the allowed origin to echo (the request's own `Origin`, already checked against the list), if any.
fn respond(s: &mut TcpStream, code: u16, ctype: &str, body: &[u8], cors: Option<&str>) {
    let reason = match code {
        200 => "OK",
        204 => "No Content",
        403 => "Forbidden",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let cors = cors.map(|o| format!("Access-Control-Allow-Origin: {o}\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: content-type\r\nAccess-Control-Max-Age: 600\r\n")).unwrap_or_default();
    let head = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nVary: Origin\r\n{cors}Connection: close\r\n\r\n", body.len());
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(body);
    let _ = s.flush();
}

// ---------------------------------------------------------------------------------------------------- the command

/// Runs until the process is stopped. Settings come from the environment (all optional): `SETL8_LIVE_BIND` (default 127.0.0.1:8797),
/// `SETL8_LIVE_PRICE_URL`, `SETL8_LIVE_WEB3_JS` (path of `@solana/web3.js/lib/index.iife.min.js`, served to the page at /web3.js),
/// `SETL8_LIVE_MOCK_PROOFS=1` (mock price proofs, source 255, instead of each market's real source format), `SETL8_LIVE_ORIGINS`
/// (the browser origins CORS allows, comma separated; default the web app and the terminal on ports 3100 and 3102; never `*`).
pub fn serve_command(r: &mut Rehearsal) -> Result<i32, String> {
    let dir = r.work.join("live");
    std::fs::create_dir_all(&dir).map_err(|e| format!("live directory: {e}"))?;
    // the rehearsal's own state.json is never rewritten by this command
    r.st_path = dir.join("driver-state.json");
    r.st.sigs.clear();
    r.quiet = true;
    // fail early when the deployment is not there
    r.config()?;
    let bind = std::env::var("SETL8_LIVE_BIND").unwrap_or_else(|_| DEFAULT_BIND.to_string());
    if !(bind.starts_with("127.0.0.1:") || bind.starts_with("localhost:") || bind.starts_with("[::1]:")) {
        return Err("SETL8_LIVE_BIND must be a loopback address: this server signs with the evaluator and keeper keys and has no login".into());
    }
    // the test hooks exist for the local selftest only
    let crash_after = std::env::var("SETL8_LIVE_CRASH_AFTER").ok().filter(|v| !v.is_empty());
    let heartbeat = std::env::var("SETL8_LIVE_HEARTBEAT_SECS").ok().filter(|v| !v.is_empty());
    if (crash_after.is_some() || heartbeat.is_some()) && r.kind != ClusterKind::Local {
        return Err("SETL8_LIVE_CRASH_AFTER and SETL8_LIVE_HEARTBEAT_SECS are test hooks of the local selftest: refused on this cluster".into());
    }
    if let Some(at) = &crash_after {
        if !["decision", "confirm_pass", "reject_pass", "finalize_pass"].contains(&at.as_str()) {
            return Err(format!("SETL8_LIVE_CRASH_AFTER: unknown point {at}"));
        }
    }
    let heartbeat_secs = match heartbeat {
        Some(v) => v.parse::<i64>().ok().filter(|x| *x >= 1).ok_or("SETL8_LIVE_HEARTBEAT_SECS: a number of seconds, at least 1")?,
        None => HEARTBEAT_SECS,
    };
    let listener = TcpListener::bind(&bind).map_err(|e| format!("bind {bind}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut srv = Server {
        hosts: BTreeMap::new(),
        dir,
        agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).build(),
        price_stub: std::env::var("SETL8_LIVE_PRICE_URL").ok().filter(|u| !u.is_empty()),
        gmx_url: std::env::var("SETL8_LIVE_GMX_URL").unwrap_or_else(|_| DEFAULT_GMX_URL.to_string()),
        hl_url: std::env::var("SETL8_LIVE_HL_URL").unwrap_or_else(|_| DEFAULT_HL_URL.to_string()),
        gmx_decimals: BTreeMap::new(),
        no_price: BTreeMap::new(),
        mids: BTreeMap::new(),
        price_tried_at: 0,
        demand_until: 0,
        mock_proofs: std::env::var("SETL8_LIVE_MOCK_PROOFS").is_ok_and(|v| v == "1"),
        web3_js: std::env::var("SETL8_LIVE_WEB3_JS").ok().map(PathBuf::from).filter(|p| Path::new(p).is_file()),
        claims: Vec::new(),
        origins: std::env::var("SETL8_LIVE_ORIGINS").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| DEFAULT_ORIGINS.to_string()).split(',').map(|o| o.trim().trim_end_matches('/').to_string()).filter(|o| !o.is_empty() && o != "*").collect(),
        candles: BTreeMap::new(),
        heartbeat_secs,
        crash_after,
    };
    srv.load_claims();
    println!("serve: live evaluator host on http://{bind}/ (cluster {}, lev {}, evaluator {})", r.st.cluster, r.ids.lev, r.keys.pubkey("evaluator"));
    println!("serve: open http://{bind}/ in the browser that holds the trader wallet (wallet network: devnet). Stop with Ctrl-C.");
    let mut next_cycle = 0i64;
    loop {
        match listener.accept() {
            Ok((mut s, _)) => {
                if let Some(req) = read_request(&mut s) {
                    let cors = origin_allowed(&srv.origins, req.origin.as_deref()).map(str::to_string);
                    if req.method == "OPTIONS" {
                        // a preflight: allowed origins get the grant, any other origin is refused (and gets no CORS header)
                        let code = if cors.is_some() { 204 } else { 403 };
                        respond(&mut s, code, "text/plain", b"", cors.as_deref());
                    } else {
                        let (code, ctype, body) = srv.route(r, &req);
                        respond(&mut s, code, ctype, &body, cors.as_deref());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(40)),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
        if wall_now() >= next_cycle {
            srv.cycle(r);
            next_cycle = wall_now() + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_prices_become_e12_without_floats() {
        assert_eq!(parse_e12("104123.5"), Some(104_123_500_000_000_000));
        assert_eq!(parse_e12("0.000012345678"), Some(12_345_678));
        assert_eq!(parse_e12("60000"), Some(60_000_000_000_000_000));
        // more than 12 decimals are cut, never rounded up
        assert_eq!(parse_e12("1.0000000000019"), Some(1_000_000_000_001));
        for bad in ["", ".5", "-1", "1e5", "abc", "0", "0.0", "1.2.3", "99999999999999999999"] {
            assert_eq!(parse_e12(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_gmx_ticker_becomes_an_e12_mid() {
        // BTC has 8 decimals: 829419936994195400000000000 / 10^22 = 82,941.99... USD
        assert_eq!(gmx_mid_e12(829_419_936_994_195_400_000_000_000, 829_419_936_994_195_400_000_000_000, 8), Some(82_941_993_699_419_540));
        // an 18-decimal token: the raw value is already 1e-12 USD
        assert_eq!(gmx_mid_e12(152_970_540_433, 152_970_540_435, 18), Some(152_970_540_434));
        // more than 18 decimals scales up; zero and overflow are refused
        assert_eq!(gmx_mid_e12(5, 5, 20), Some(500));
        assert_eq!(gmx_mid_e12(0, 0, 8), None);
        assert_eq!(gmx_mid_e12(u128::MAX, 1, 8), None);
    }

    /// The launch file's own symbols, by source.
    fn launch_symbols(source: u8) -> Vec<String> {
        let text = include_str!("../../../config/launch.json");
        crate::launch::parse(text).unwrap().markets.into_iter().filter(|m| m.source == source).map(|m| m.symbol).collect()
    }

    // captured 15 Nov 2026 from the public endpoints, trimmed to the launch symbols (and XAUT, which must not be taken for GOLD)
    #[test]
    fn the_real_gmx_answers_price_every_gmx_launch_market() {
        let tokens: Value = serde_json::from_str(include_str!("testdata/gmx-tokens.json")).unwrap();
        let tickers: Value = serde_json::from_str(include_str!("testdata/gmx-tickers.json")).unwrap();
        let dec = gmx_token_decimals(&tokens);
        let want = [
            ("BTC", 65_469_332_748_098_094u64),
            ("ETH", 1_831_759_230_045_820),
            ("SOL", 72_777_292_537_409),
            ("GOLD", 3_847_365_000_000_000),
            ("SILVER", 47_865_000_000_000),
            ("WTIOIL", 87_785_000_000_000),
            ("BRENTOIL", 93_475_000_000_000),
            ("SPY", 750_555_000_000_000),
            ("QQQ", 673_125_000_000_000),
        ];
        assert_eq!(launch_symbols(SOURCE_GMX_TICKERS), want.iter().map(|w| w.0.to_string()).collect::<Vec<_>>());
        for (symbol, e12) in want {
            assert_eq!(gmx_price(&dec, &tickers, symbol), Ok(e12), "{symbol}");
        }
        // the bare-list shape of /tokens is read too
        assert_eq!(gmx_token_decimals(&tokens["tokens"]), dec);
        // a symbol the venue does not list, a symbol listed twice, a token without decimals, an unusable price
        assert!(gmx_price(&dec, &tickers, "PLATINUM").unwrap_err().starts_with("not on the venue"));
        let mut twice = tickers.as_array().unwrap().clone();
        twice.push(twice.iter().find(|r| r["tokenSymbol"] == "GOLD").unwrap().clone());
        assert!(gmx_price(&dec, &Value::Array(twice), "GOLD").unwrap_err().starts_with("ambiguous"));
        assert!(gmx_price(&BTreeMap::new(), &tickers, "BTC").unwrap_err().contains("no decimals"));
        assert!(gmx_price(&dec, &json!([{"tokenSymbol": "BTC", "tokenAddress": tickers[0]["tokenAddress"], "minPrice": "x", "maxPrice": "1"}]), "BTC").is_err());
        assert!(gmx_price(&dec, &json!({"error": "down"}), "BTC").is_err());
    }

    #[test]
    fn the_real_hyperliquid_answer_prices_every_xyz_launch_market_by_its_oracle_price() {
        let v: Value = serde_json::from_str(include_str!("testdata/hl-xyz-metaAndAssetCtxs.json")).unwrap();
        let want = [
            ("xyz:JP225", "60600.0"),
            ("xyz:KR200", "801.4"),
            ("xyz:AAPL", "356.81"),
            ("xyz:AMD", "521.72"),
            ("xyz:AMZN", "263.52"),
            ("xyz:GOOGL", "292.78"),
            ("xyz:META", "637.07"),
            ("xyz:MSFT", "520.06"),
            ("xyz:NFLX", "61.642"),
            ("xyz:NVDA", "160.54"),
            ("xyz:PLTR", "164.01"),
            ("xyz:TSLA", "388.04"),
        ];
        assert_eq!(launch_symbols(SOURCE_HL_XYZ), want.iter().map(|w| w.0.to_string()).collect::<Vec<_>>());
        for (symbol, oracle) in want {
            assert_eq!(hl_xyz_price(&v, symbol), Ok(parse_e12(oracle).unwrap()), "{symbol}");
        }
        // the oracle price, not the book mid (they differ in the capture: 60600.0 against 60615.5)
        assert_eq!(v[1][12]["midPx"], "60615.5");
        assert_eq!(hl_xyz_price(&v, "xyz:JP225"), Ok(60_600_000_000_000_000));
        // the dex spells its names with the prefix; the bare name is not a market
        assert!(hl_xyz_price(&v, "AAPL").unwrap_err().starts_with("not on the venue"));
        // no oracle price: no price (never the mid), and a delisted market has none
        let mut no_oracle = v.clone();
        no_oracle[1][12].as_object_mut().unwrap().remove("oraclePx");
        assert!(hl_xyz_price(&no_oracle, "xyz:JP225").is_err());
        let mut delisted = v.clone();
        delisted[0]["universe"][12]["isDelisted"] = json!(true);
        assert_eq!(hl_xyz_price(&delisted, "xyz:JP225"), Err("delisted on the venue"));
        assert!(hl_xyz_price(&json!({"error": "down"}), "xyz:JP225").is_err());
    }

    #[test]
    fn cors_echoes_only_a_listed_origin() {
        let allowed: Vec<String> = DEFAULT_ORIGINS.split(',').map(str::to_string).collect();
        assert_eq!(origin_allowed(&allowed, Some("http://127.0.0.1:3100")), Some("http://127.0.0.1:3100"));
        assert_eq!(origin_allowed(&allowed, Some("http://localhost:3102")), Some("http://localhost:3102"));
        for refused in ["http://127.0.0.1:3101", "http://evil.example", "https://127.0.0.1:3100", "http://127.0.0.1:3100/", "*", "null", ""] {
            assert_eq!(origin_allowed(&allowed, Some(refused)), None, "{refused}");
        }
        // no Origin header (the built-in page, curl, the journeys): no CORS header, and the request is served as before
        assert_eq!(origin_allowed(&allowed, None), None);
        let head = "OPTIONS /order HTTP/1.1\r\nHost: x\r\nORIGIN:  http://127.0.0.1:3102 \r\nAccess-Control-Request-Method: POST";
        assert_eq!(header_value(head, "origin").as_deref(), Some("http://127.0.0.1:3102"));
        assert_eq!(header_value("GET / HTTP/1.1\r\nHost: x", "origin"), None);
    }

    #[test]
    fn venue_candles_become_ascending_candles() {
        // GMX answers newest first; captured shape, 17 Nov 2026
        let gmx = json!({"period": "1m", "candles": [[1794893400, 64927.89, 64941.54, 64926.33, 64935.24], [1794893340, 64945.47, 64946.01, 64924.55, 64927.89], [1794893340, 1.0, 1.0, 1.0, 1.0], ["bad"]]});
        let c = gmx_candles(&gmx);
        assert_eq!(c.len(), 2);
        assert_eq!((c[0]["time"].as_i64(), c[1]["time"].as_i64()), (Some(1794893340), Some(1794893400)));
        assert_eq!(c[1], json!({"time": 1794893400, "open": 64927.89, "high": 64941.54, "low": 64926.33, "close": 64935.24}));
        assert!(gmx_candles(&json!({"error": "down"})).is_empty());
        // Hyperliquid: open time in ms, decimal strings
        let hl = json!([{"t": 1794884400000u64, "T": 1794887999999u64, "s": "xyz:AAPL", "i": "1h", "o": "352.51", "c": "353.73", "h": "353.8", "l": "352.27", "v": "1.0", "n": 3}, {"t": 1794880800000u64, "o": "352.65", "c": "352.5", "h": "353.08", "l": "352.45"}, {"t": 1, "o": "x", "c": "1", "h": "1", "l": "1"}]);
        let c = hl_candles(&hl);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0], json!({"time": 1794880800, "open": 352.65, "high": 353.08, "low": 352.45, "close": 352.5}));
        assert_eq!(c[1]["time"], 1794884400);
        assert!(hl_candles(&json!({"error": "down"})).is_empty());
    }

    #[test]
    fn stub_candles_are_deterministic_and_end_at_the_stub_price() {
        let mid = 100_000_500_000_000_000u64; // 100,000.50
        let a = stub_candles(mid, 1_794_900_007, 60);
        assert_eq!(a, stub_candles(mid, 1_794_900_050, 60), "the same candle of time gives the same answer");
        assert_eq!(a.len(), CANDLE_LIMIT);
        assert_eq!(a.last().unwrap()["time"], 1_794_900_000);
        assert!((a.last().unwrap()["close"].as_f64().unwrap() - 100_000.5).abs() < 1e-6);
        for w in a.windows(2) {
            assert_eq!(w[1]["time"].as_i64().unwrap() - w[0]["time"].as_i64().unwrap(), 60);
            assert!((w[1]["open"].as_f64().unwrap() - w[0]["close"].as_f64().unwrap()).abs() < 1e-6, "each candle opens where the last closed");
        }
        for c in &a {
            let f = |k: &str| c[k].as_f64().unwrap();
            assert!(f("low") <= f("open").min(f("close")) && f("high") >= f("open").max(f("close")) && f("low") > 0.0);
        }
    }

    #[test]
    fn only_a_signed_open_account_or_request_advance_is_relayed() {
        use solana_keypair::Keypair;
        use solana_signer::Signer;
        let lev = Pubkey::new_unique();
        let ids = ix::Ids { lev, vault: Pubkey::new_unique() };
        let trader = Keypair::new();
        let bh = solana_hash::Hash::default();
        let signed = |ixs: &[anchor_lang::solana_program::instruction::Instruction]| {
            let mut tx = Transaction::new_unsigned(Message::new_with_blockhash(ixs, Some(&trader.pubkey()), &bh));
            tx.try_partial_sign(&[&trader], bh).unwrap();
            tx
        };
        let advance = ix::request_advance(&ids, &trader.pubkey(), 3);
        // the instruction alone, and with compute-budget and Lighthouse instructions around it
        assert_eq!(relayable(&signed(std::slice::from_ref(&advance)), &lev), Ok("request_advance"));
        let guard = anchor_lang::solana_program::instruction::Instruction { program_id: LIGHTHOUSE, accounts: vec![], data: vec![1, 2, 3] };
        assert_eq!(relayable(&signed(&[ix::compute_budget_limit(400_000), ix::compute_budget_price(5), advance.clone(), guard]), &lev), Ok("request_advance"));
        let mut open = advance.clone();
        open.data = ix::anchor_disc("open_account").to_vec();
        assert_eq!(relayable(&signed(std::slice::from_ref(&open)), &lev), Ok("open_account"));
        // not signed
        let unsigned = Transaction::new_unsigned(Message::new_with_blockhash(std::slice::from_ref(&advance), Some(&trader.pubkey()), &bh));
        assert!(relayable(&unsigned, &lev).unwrap_err().contains("not fully signed"));
        // another program (a transfer), alone or beside the allowed instruction
        let transfer = anchor_lang::solana_program::system_instruction::transfer(&trader.pubkey(), &Pubkey::new_unique(), 1);
        assert!(relayable(&signed(std::slice::from_ref(&transfer)), &lev).unwrap_err().contains("relays only"));
        assert!(relayable(&signed(&[advance.clone(), transfer]), &lev).unwrap_err().contains("relays only"));
        // another instruction of the same program, two allowed instructions, or none at all
        let mut other = advance.clone();
        other.data = ix::anchor_disc("post_journal").to_vec();
        assert!(relayable(&signed(&[other]), &lev).unwrap_err().contains("another instruction"));
        assert!(relayable(&signed(&[advance.clone(), open]), &lev).unwrap_err().contains("more than one"));
        assert!(relayable(&signed(&[ix::compute_budget_limit(1)]), &lev).unwrap_err().contains("no open_account"));
        // the same instruction for another deployment of the program is not this host's
        assert!(relayable(&signed(&[advance]), &Pubkey::new_unique()).is_err());
    }

    #[test]
    fn closes_become_trades_with_the_fees_of_their_market() {
        use journal_types::{CloseReason, FeeKind, JournalBatch, JournalEvent, OrderKind, Side, NO_PROOF};
        let close = |market: u16, side: Side, pnl: i64, credited: i64, quick: bool, reason: CloseReason| JournalEvent::Close { market, side, qty: 400, entry_e12: 100_000_000_000_000_000, exit_e12: 101_000_000_000_000_000, time: 1_000_050, timer_start: 1_000_000, pnl, quick, credited, reason, intent_id: 7, proof: NO_PROOF };
        let fill = |market: u16| JournalEvent::Fill { market, side: Side::Long, order_kind: OrderKind::Market, qty: 400, price_e12: 100_000_000_000_000_000, time: 1_000_000, avg_entry_after: 100_000_000_000_000_000, margin: 1, sl: 0, tp: 0, intent_id: 6, proof: NO_PROOF };
        let fee = |kind: FeeKind, market: u16, amount: u64| JournalEvent::Fee { kind, market, amount, time: 1_000_000 };
        let batch = |first_seq: u64, events: Vec<JournalEvent>| JournalBatch { first_seq, prev_hash: [0; 32], events, proofs: vec![] };
        // the evaluator's order: a Fill then its commission; a Close then its commission
        let batches = || {
            vec![
                (1u8, batch(1, vec![fill(0), fee(FeeKind::Commission, 0, 8), fill(2), fee(FeeKind::Commission, 2, 5)])),
                (1, batch(5, vec![fee(FeeKind::Holding, 0, 3)])),
                (1, batch(6, vec![close(0, Side::Long, 400, 400, false, CloseReason::Manual), fee(FeeKind::Commission, 0, 9)])),
                // market 0 opens again at once: its new commission belongs to the NEXT trade, not to the closed one
                (1, batch(8, vec![fill(0), fee(FeeKind::Commission, 0, 7)])),
                (2, batch(10, vec![close(2, Side::Short, -300, -150, true, CloseReason::StopLoss), fee(FeeKind::Commission, 2, 4)])),
            ]
        };
        let run = || {
            let (mut book, mut trades) = (FeeBook::default(), Vec::new());
            for (phase, b) in batches() {
                collect_trades(&b, phase, &mut book, &mut trades);
            }
            (book, trades)
        };
        let (book, trades) = run();
        assert_eq!(trades.len(), 2);
        let t = &trades[0];
        assert_eq!((t["id"].as_str(), t["market"].as_u64(), t["side"].as_str()), (Some("6-0"), Some(0), Some("long")));
        // opening commission 8 + holding 3 + closing commission 9
        assert_eq!((t["pnl_micro"].as_i64(), t["credited_micro"].as_i64(), t["fees_micro"].as_u64()), (Some(400), Some(400), Some(20)));
        assert_eq!((t["opened_at"].as_i64(), t["closed_at"].as_i64(), t["phase"].as_u64(), t["quick"].as_bool()), (Some(1_000_000), Some(1_000_050), Some(1), Some(false)));
        assert_eq!((t["entry_e12"].as_str(), t["exit_e12"].as_str(), t["reason"].as_str()), (Some("100000000000000000"), Some("101000000000000000"), Some("Manual")));
        // a quick short closed by its stop in phase 2: half credited; its own two commissions
        let u = &trades[1];
        assert_eq!((u["side"].as_str(), u["fees_micro"].as_u64(), u["reason"].as_str(), u["phase"].as_u64(), u["credited_micro"].as_i64(), u["quick"].as_bool()), (Some("short"), Some(9), Some("StopLoss"), Some(2), Some(-150), Some(true)));
        // every fee is in the total; the reopened market 0 still holds its opening commission for its next trade
        assert_eq!(book.total, 36);
        assert_eq!(book.open.get(&0), Some(&7));
        // replaying the same batches from scratch gives the same list (what a restart does)
        assert_eq!(run().1, trades);
    }

    #[test]
    fn a_session_key_signs_for_the_trader_only_after_its_delegation_and_until_its_expiry() {
        use ed25519_dalek::Signer as _;
        let trader = seeded(1);
        let session = seeded(2);
        let account = Pubkey::new_unique();
        let (t, s) = (trader.public.to_bytes(), session.public.to_bytes());
        let now = 1_794_900_000;
        // an order message whose client time is `time`
        let msg = |time: i64| {
            let mut order = [0u8; ORDER_LEN];
            order[40..48].copy_from_slice(&time.to_le_bytes());
            evaluator::codec::signing_message(&account.to_bytes(), 3, &order)
        };
        assert_eq!(message_client_time(&msg(now + 5)), Some(now + 5));
        let v = SessionVerifier::default();
        // the trader's own signature: always
        assert!(v.verify(&t, &msg(now), &trader.sign(&msg(now)).to_bytes()));
        // the session's signature: refused before the delegation is applied
        assert!(!v.verify(&t, &msg(now), &session.sign(&msg(now)).to_bytes()));
        // the delegation: checked, then registered
        let expiry = now + 3600;
        let deleg = trader.sign(&session_message(&account, &s, expiry)).to_bytes();
        assert_eq!(check_delegation(&account, &t, &s, expiry, now, &deleg), Ok(()));
        v.sessions.lock().unwrap().push(Session { key: s, expiry });
        assert!(v.verify(&t, &msg(now + 10), &session.sign(&msg(now + 10)).to_bytes()));
        // an order dated after the expiry, or signed by another key, is refused
        assert!(!v.verify(&t, &msg(expiry + 1), &session.sign(&msg(expiry + 1)).to_bytes()));
        let other = seeded(3);
        assert!(!v.verify(&t, &msg(now + 10), &other.sign(&msg(now + 10)).to_bytes()));
        // bad delegations: wrong signer, other account, too long, expired, the wallet key itself
        assert!(check_delegation(&account, &t, &s, expiry, now, &session.sign(&session_message(&account, &s, expiry)).to_bytes()).unwrap_err().contains("not signed"));
        assert!(check_delegation(&Pubkey::new_unique(), &t, &s, expiry, now, &deleg).unwrap_err().contains("not signed"));
        let long = now + SESSION_MAX_SECS + 1;
        assert!(check_delegation(&account, &t, &s, long, now, &trader.sign(&session_message(&account, &s, long)).to_bytes()).unwrap_err().contains("12 hours"));
        assert!(check_delegation(&account, &t, &s, now, now, &trader.sign(&session_message(&account, &s, now)).to_bytes()).unwrap_err().contains("expired"));
        assert!(check_delegation(&account, &t, &t, expiry, now, &trader.sign(&session_message(&account, &t, expiry)).to_bytes()).unwrap_err().contains("must not be"));
        assert_eq!(String::from_utf8(session_message(&account, &s, expiry)).unwrap(), format!("SL8LEV-SESSION|{account}|{}|{expiry}", bs58::encode(s).into_string()));
    }

    /// A keypair from a fixed seed (test keys only).
    fn seeded(seed: u8) -> ed25519_dalek::Keypair {
        let secret = ed25519_dalek::SecretKey::from_bytes(&[seed; 32]).unwrap();
        let public = ed25519_dalek::PublicKey::from(&secret);
        ed25519_dalek::Keypair { secret, public }
    }

    #[test]
    fn hex_round_trips_and_refuses_junk() {
        assert_eq!(unhex("00ff10Ab"), Some(vec![0, 255, 16, 171]));
        assert_eq!(unhex(&hex(&[1, 2, 3])), Some(vec![1, 2, 3]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn a_request_head_yields_method_path_query_and_length() {
        let (m, p, q, len) = parse_head("POST /order?x=1&trader=abc HTTP/1.1\r\nHost: x\r\ncontent-length: 12").unwrap();
        assert_eq!((m.as_str(), p.as_str(), len), ("POST", "/order", 12));
        assert_eq!(q.get("trader").map(String::as_str), Some("abc"));
        let (_, p, q, len) = parse_head("GET / HTTP/1.1").unwrap();
        assert_eq!((p.as_str(), q.len(), len), ("/", 0, 0));
        assert!(parse_head("").is_none());
    }

    #[test]
    fn a_chain_view_survives_the_log() {
        let v = ChainView { seq: 7, journal_hash: [9; 32], b: 2_500_000_000, flat: true, phase: 2 };
        assert_eq!(view_from(&view_json(&v)), Some(v));
        assert_eq!(view_from(&json!({"seq": 1})), None);
    }

    #[test]
    fn the_live_batches_never_ask_for_a_lookup_table() {
        assert!(!policy(false).allow_lookup_table && !policy(false).heartbeat);
        assert!(policy(true).heartbeat);
    }
}
