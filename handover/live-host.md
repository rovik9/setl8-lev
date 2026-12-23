# Live evaluator host (`serve`) — status: BUILT; BOTH LOCAL SELFTEST JOURNEYS PASS (43 + 71 CHECKS); ON DEVNET ONLY READ-ONLY CHECKS WERE RUN

Written 14 and 15 Nov 2026 by hand without a compiler; built, corrected and run on 15 Nov 2026 (branch `live-host`).

| What | Result | Evidence |
|---|---|---|
| Build, unit tests, clippy | PASS | `cargo build --release --offline --locked`, `cargo test --release --offline --locked` (69 passed, 1 ignored), `cargo clippy --offline --locked --all-targets -- -D warnings` |
| The whole loop on the local validator | PASS, 43 of 43 | `node tools/devnet-rehearsal/smoke/journey.mjs`; output with every signature in `handover/live-host-selftest.txt` |
| Crash recovery, reject_pass, every order kind, heartbeat, two traders, second settle, long log | PASS, 71 of 71 | `node tools/devnet-rehearsal/smoke/journey2.mjs`; output in `handover/live-host-selftest-2.txt` |
| Real prices for all 21 launch markets | PASS (public HTTP reads) | the table below; unit tests on captured answers of both venues (`src/testdata/`) |
| Devnet, without a wallet | PASS (read-only) | `/health`, `/markets`, `/tiers`, the page in a headless browser (first run, 15 Nov) |
| Devnet, a real wallet buying and trading | NOT RUN | needs a human wallet; steps below |

Each journey ran on a fresh local validator: `journey2.mjs` against the final binary (f6dd524), `journey.mjs` against 857c85c. The one later
change only adds the early-`Settle` check, which does not apply to the vault's first payout cycle, the only one `journey.mjs` runs.

What `journey.mjs` proves: faucet; `open_account` from the transaction the host builds for the wallet; a signed 93-byte market order
-> fill -> `post_journal` about 2 s later; close above +8%; `request_advance` + `/pass` in phase 1 and 2; `/finalize` refused with 6023
`PassDelayNotElapsed`, then accepted; `/settle` pays exactly 200.000000 test USDC; refusals (`BadSignature`, `BadNonce`, no fresh
price); `kill -9` with a position open and a restart; a static-floor breach posts `report_fail`.

What `journey2.mjs` proves (four traders, the localnet-only test hooks):

| Path | Result |
|---|---|
| Crash right after `confirm_pass` landed, phase 1 | After the restart the account is in phase 2 in the evaluator and on chain, in sync, and trades. |
| Crash right after `confirm_pass` landed, phase 2 | Evaluator frozen, chain confirmed, `/pass` answers "already confirmed", `/finalize` refused before the delay and accepted after it. |
| Crash right after `finalize_pass` landed | Next phase started on load, the claim is back in `claims.json`, `/settle` pays +200.000000, a second `/finalize` is refused with a plain message. |
| Crash after the decision was logged, before any transaction | The restart sends exactly one `confirm_pass`; `/pass` then answers "already confirmed". |
| `reject_pass` | Real path: a resting limit order. The program accepts `request_advance` (it sees flat and the target), the evaluator rejects (`Other`: pending orders left) and `reject_pass` lands. Also with a crash right after it. After a cancel the same request is confirmed. |
| Limit, stop, cancel, set-SL/TP through `POST /order` | A limit fills when the price crosses, an SL closes the position with no order sent, a stop fills when the price rises through it, a cancel removes a resting order. |
| Heartbeat batch | With `SETL8_LIVE_HEARTBEAT_SECS=10`: the chain seq grows with a position open and no order sent, twice. |
| Two traders interleaved | Both in sync; one breaches the static floor and fails, the other stays active and closes. |
| Second `/settle` inside the vault's 5-day gap | HTTP 409 with a plain message naming the earliest start; the host checks the vault's gap first and sends no transaction; the claim stays in `claims.json`; nothing paid; the same answer again. |
| Restart with a long log | A position held 602 s: 558 log lines, 33,402 bytes; the first `GET /account` after the restart took 54 ms. |

Test hooks (refused unless the cluster is the local validator): `SETL8_LIVE_CRASH_AFTER=decision|confirm_pass|reject_pass|finalize_pass`
exits the process at that point with code 86; `SETL8_LIVE_HEARTBEAT_SECS` shortens the 300 s heartbeat.

## Prices (decisions 50, 55, 56)

Each market is priced by its own launch source. `SETL8_LIVE_PRICE_URL` set = one stub endpoint for every market (the selftests).

- **Source 2, GMX** (`https://arbitrum-api.gmxinfra.io`): `/tokens` answers `{"tokens":[{symbol,address,decimals}]}`; `/prices/tickers`
  answers a list of `{tokenSymbol, tokenAddress, minPrice, maxPrice, updatedAt, timestamp}`. Price = mean of min and max divided by
  `10^(30 - decimals)` (the probe's formula A). The join is by token ADDRESS, not by symbol. The nine launch symbols are spelled on the
  venue exactly as in `config/launch.json` (BTC, ETH, SOL, GOLD, SILVER, WTIOIL, BRENTOIL, SPY, QQQ). Checked against Coinbase spot on
  15 Nov: BTC 64,539 vs 64,554, ETH 1,812.6 vs 1,813.1, SOL 71.370 vs 71.39 (2 to 3 basis points apart: a different venue, the same scale).
- **Source 4, Hyperliquid `xyz` dex** (`metaAndAssetCtxs` with `dex: "xyz"`): `[ {universe:[{name}]}, [ {oraclePx, markPx, midPx} ] ]`,
  names WITH the prefix (`xyz:AAPL`). The price is `oraclePx` only (decision 50: never the book mid or `markPx`); the hand-written
  fallback to `midPx` was removed.

`GET /markets` now gives every market `in_session` and `state`: `live`, or the reason it cannot be traded. Devnet host, Sunday
15 Nov 2026 16:45 UTC:

| id | symbol | source | price (USD) | in session | state |
|---|---|---|---|---|---|
| 0 | BTC | 2 | 64697.5279 | yes | live |
| 1 | ETH | 2 | 1816.3042 | yes | live |
| 2 | SOL | 2 | 71.4761 | yes | live |
| 3 | GOLD | 2 | 3842.5350 | no | closed session |
| 4 | SILVER | 2 | 47.7750 | no | closed session |
| 5 | WTIOIL | 2 | 87.5650 | no | closed session |
| 6 | BRENTOIL | 2 | 93.3150 | no | closed session |
| 7 | SPY | 2 | 750.8250 | no | closed session |
| 8 | QQQ | 2 | 673.8650 | no | closed session |
| 9 | xyz:JP225 | 4 | 60601.0000 | no | closed session |
| 10 | xyz:KR200 | 4 | 803.8400 | no | closed session |
| 11 | xyz:AAPL | 4 | 356.1500 | no | closed session |
| 12 | xyz:AMD | 4 | 521.3500 | no | closed session |
| 13 | xyz:AMZN | 4 | 263.1200 | no | closed session |
| 14 | xyz:GOOGL | 4 | 291.9900 | no | closed session |
| 15 | xyz:META | 4 | 633.5700 | no | closed session |
| 16 | xyz:MSFT | 4 | 519.4700 | no | closed session |
| 17 | xyz:NFLX | 4 | 61.6230 | no | closed session |
| 18 | xyz:NVDA | 4 | 160.6900 | no | closed session |
| 19 | xyz:PLTR | 4 | 164.3100 | no | closed session |
| 20 | xyz:TSLA | 4 | 387.1800 | no | closed session |

All 21 markets have a price from their venue. Eighteen were outside their launch session (a Sunday), so only BTC, ETH and SOL were
tradable at that moment. Not checked: the eighteen during their sessions.

What was assumed when the code was written, and what turned out:

| Assumption | Outcome |
|---|---|
| The code compiles (both hand-written rounds) | It did, both times. One clippy finding in round one. |
| `PASS_REQUESTED = 1`, `PASS_CONFIRMED = 2` | Correct; imported from `setl8_lev_trading::constants`. |
| The crash-gap reconcile | Correct as written: every crash point recovers (table above). No change was needed. |
| GMX `/tokens` and `/prices/tickers` shapes, the decimals formula, the symbols | Correct. Changed: the join is now by token address; a symbol listed twice is refused. |
| Hyperliquid universe names, `oraclePx` | Names correct (`xyz:` prefix). Changed: no fallback to `midPx`; a delisted market has no price. |
| A second payout cycle inside the gap gives a clear error | It gave the raw program error text, after having already sent `reconcile_product`. Changed: the vault's gap (`HEARTBEAT_MIN_GAP_SECS`, 432,000 s) is checked first and nothing is sent; 6027 `HeartbeatTooEarly` still maps to the same plain message if the clock estimate is off. |
| A batch may need more than 200,000 CU | Not seen: `post_journal` at most 82,551 CU, `report_fail` 131,861 CU in the first run. |

How to run it:

```
# local (no devnet, no wallet); COPYFILE_DISABLE=1 is needed on this Mac or the validator refuses its own genesis archive
COPYFILE_DISABLE=1 scripts/devnet-rehearsal.sh selftest start
scripts/devnet-rehearsal.sh selftest run --only S0,S1      # the vault, the config, the markets, the rule set: `serve` needs them
node tools/devnet-rehearsal/smoke/journey.mjs               # about 4 minutes
scripts/devnet-rehearsal.sh selftest stop                   # journey2 needs a FRESH validator (its first /settle must be the vault's first cycle)
COPYFILE_DISABLE=1 scripts/devnet-rehearsal.sh selftest start && scripts/devnet-rehearsal.sh selftest run --only S0,S1
node tools/devnet-rehearsal/smoke/journey2.mjs              # about 10 minutes
scripts/devnet-rehearsal.sh selftest stop

# devnet
scripts/devnet-rehearsal.sh --cluster devnet serve          # then open http://127.0.0.1:8797/
```

With the demo stack: `~/Documents/setl8-integration/demo-up.sh live-host` starts only this host, `demo-down.sh live-host` stops it,
`demo-up.sh status` and `demo-preflight.sh` show it. The front (branch `live-host-link`) shows an external link "Live devnet terminal"
on `/my-account` and in the landing footer only when it is built or started with `VITE_LIVE_HOST_URL=http://127.0.0.1:8797/`.

If `cargo build --offline` says "failed to download": cargo cleaned its crate cache. Build with the directory source the script's
`build` command makes: `--config 'source.crates-io.replace-with="vendored-local"' --config "source.vendored-local.directory=\"$HOME/.setl8-devnet-lev/vendor-tools\""`.

## What it is

One new command of the existing driver, `devnet-rehearsal serve`, started with `scripts/devnet-rehearsal.sh --cluster devnet serve`
(or `scripts/devnet-rehearsal.sh selftest serve` against the local validator). It serves a single page on `http://127.0.0.1:8797/`
and closes the gap the app never closed: a purchased account that trades with a real wallet and is settled on chain.

| Step | Who signs | Instruction |
|---|---|---|
| Test USDC for the wallet | keeper (test mint authority) | `mint_to`, token account, 0.05 SOL if the wallet is short |
| Buy an account | trader wallet (transaction) | `open_account` |
| Order | trader wallet (93-byte message, no funds move) | none; the evaluator executes it at the next real mid price |
| Journal | evaluator key | `post_journal` / `report_fail` |
| Ask for the pass | trader wallet (transaction) | `request_advance` |
| Decide the pass | evaluator key | `confirm_pass` / `reject_pass` |
| After the delay | keeper | `touch_activity`, `finalize_pass` (queues the vault claim) |
| Payout | keeper | `reconcile_product`, `begin_heartbeat`, `settle_claims`, `finalize_heartbeat` |

It reuses, unchanged: the reference evaluator (`crates/evaluator`), the instruction builders (`ix.rs`), the transaction sender and
the `Net` implementation of `Rehearsal` (`post` waits for the cluster clock, skips a batch the chain already holds and compares the
stored account with the evaluator after every post). The programs are untouched.

## Files

- `tools/devnet-rehearsal/src/serve.rs` (new): HTTP server on std `TcpListener` (no new dependency), the per-account evaluator host,
  the input log and its replay, the actions.
- `tools/devnet-rehearsal/src/serve_ui.html` (new): the page (`include_str!`). Loads `/web3.js` from `SETL8_LIVE_WEB3_JS`.
- `tools/devnet-rehearsal/src/main.rs`: `pub mod serve;`, the `serve` command, the usage line.
- `scripts/devnet-rehearsal.sh`: `serve` for devnet and for the selftest, `live_env`.

## Endpoints

`GET /` page · `GET /health` · `GET /markets` · `GET /tiers` · `GET /wallet?trader=` · `GET /account?trader=&challenge_id=` ·
`GET /tx/open-account?trader=&tier=` · `GET /tx/request-advance?trader=&challenge_id=` · `POST /faucet {trader}` ·
`POST /order {trader, challenge_id, nonce, order (48 bytes hex), sig (64 bytes hex)}` · `POST /pass` · `POST /finalize` · `POST /settle`.

Added on branch `app-host` (17 Nov) for the browser apps (web on 3100, terminal on 3102); journey3.mjs checks each one
(`handover/live-host-selftest-3.txt`, 31 of 31), unit tests in `serve.rs`:

- **CORS**: `SETL8_LIVE_ORIGINS` (comma separated; default `http://127.0.0.1:3100,http://127.0.0.1:3102,http://localhost:3100,http://localhost:3102`;
  `*` is ignored). A listed `Origin` gets `Access-Control-Allow-Origin: <that origin>`, `Vary: Origin`, methods `GET, POST, OPTIONS`,
  header `content-type`, max-age 600; its preflight answers 204. Any other origin gets no CORS header (its preflight 403). A request
  with no `Origin` (the built-in page, curl, the journeys) is served exactly as before.
- **`GET /candles?market=<id>&interval=1m|5m|15m|1h|4h|1d`** → `{"market":0,"symbol":"BTC","interval":"1m","candles":[{"time":1794893340,"open":64945.47,"high":64946.01,"low":64924.55,"close":64927.89},...]}`
  oldest first, up to 300; `time` = candle open, unix seconds; prices are JSON numbers (display only, never fed to the evaluator).
  Source 2 → GMX `/prices/candles?tokenSymbol=&period=&limit=300`; source 4 → Hyperliquid `candleSnapshot` (coin `xyz:...`). Cached 5 s per
  (market, interval); a venue failure returns the last cached answer, else 502. Stub mode: 300 deterministic candles ending at the stub
  price (no outbound call). Unknown market or interval → 400.
- **`GET /trades?trader=&challenge_id=`** → `{"account":..,"trades":[{"id":"<batch first seq>-<event index>","market":0,"symbol":"BTC","side":"long|short","qty":100000,"entry_e12":"..","exit_e12":"..","pnl_micro":237976,"credited_micro":237976,"fees_micro":..,"quick":false,"reason":"Manual|StopLoss|TakeProfit|Flip|Breach|Fail","opened_at":..,"closed_at":..,"phase":1,"intent_id":2}],"summary":{"closed":1,"wins":1,"losses":0,"credited_micro":..,"fees_micro":..}}`.
  One entry per journal `Close` event of the account's drained batches, oldest first. `pnl_micro` is the price P&L of the closed
  quantity, `credited_micro` what the balance received (half of a profit for a quick trade, closed within 45 s), `fees_micro` the
  commissions and holding fees charged on that market while the position was open plus the commission of the close; `opened_at` is
  the position's timer start. The balance change of an account equals the sum of `credited_micro` minus `summary.fees_micro`.
  The list is rebuilt by the log replay (each `d` entry drains the same batches again), so a restart gives the same answer; no extra
  file. NOT available: the fill-by-fill history of a position (only its closes), and trades of an account whose log this host did not write.
- **`POST /tx/send {"transaction_base64"}`** → `{"signature":"..","instruction":"open_account|request_advance"}`. Relays a wallet-signed
  legacy transaction through the host's own RPC (preflight on, no wait for confirmation) so the browser needs no RPC endpoint. Accepted
  only when every signature is present and, ignoring ComputeBudget and Lighthouse instructions, it holds exactly one instruction: this
  program's `open_account` or `request_advance` (program id and Anchor discriminator). Anything else → 400 and nothing is sent; a refused
  preflight → 409 with the program's message.
- **`GET /vault`** → `{"vault_program","vault_state","currency","pools":[{"symbol":"USDC","mint","pool","balance_micro","floor_micro"},{"symbol":"USDT",..}],"open_claims_count","open_claims_total_micro","cycle_id","cycle_active","last_cycle_started_at","next_cycle_allowed_at","min_gap_secs":432000,"cluster_time","host_claims":[{"claim","trader","request_id","owed_micro"}]}`.
  Read only. `next_cycle_allowed_at` = last cycle start + 432,000 s (the vault's 5-day minimum gap), or the cluster time when no cycle has run.

- **`POST /session {trader, challenge_id, session (base58 public key), expiry (unix s), sig (hex)}`** → `{"session","expiry","note"}`:
  one-click trading (PORT-SPEC, OFF by default in the terminal). `sig` is the trader wallet's signature over the text
  `SL8LEV-SESSION|<account base58>|<session public key base58>|<expiry>`; the expiry must be in the future and at most 12 h away;
  the session key must not be the wallet key. The delegation is written to the account log (`{"k":"sess",...}`) BEFORE any order
  can use it, and every replay re-checks it, so a restart accepts exactly the same orders (journey3 section 6: same head after a
  restart). The account's verifier (`SessionVerifier`) accepts the wallet key, or a delegated session key for an order whose own
  `client_time` is not after the session's expiry (the order's time, not the wall clock: replay is deterministic).

### One-click trading trades verifiability for convenience (read before turning it on)

Every order of the normal mode is signed by the trader's wallet, so anyone can check the posted intents against the trader key.
A session-signed order is signed by a key the wallet delegated: **the public verifier (`setl8-verify`) checks the wallet key only
and does NOT accept session-signed intents.** An account traded in one-click mode is therefore not independently verifiable from
its intents file until the verifier learns delegations (it would need the `sess` entries: the delegation text, the wallet's
signature over it and the expiry). This mode is a devnet convenience. The session secret lives in the browser tab's memory only
(never stored); closing the tab, switching it off or 12 hours end it. With the toggle off, behaviour is exactly as before.

## Honest limits (say these out loud when showing it)

1. Prices are real public prices from each market's launch source (GMX tickers, the Hyperliquid xyz oracle price), fetched by plain
   HTTP once a second while a page or an account needs them. The on-chain `PriceProof` is NOT a signed oracle update: the deployed
   devnet build checks its shape only.
2. The server has no login and signs with the evaluator and keeper keys. It refuses to bind anything but loopback. Devnet only.
3. An account whose journal already has entries this server did not write (seq > 0 with no local log) cannot be adopted.
4. The input log grows by about one line a second while a position is open (558 lines in 10 minutes). No rotation yet. Loading replays
   the whole log: 54 ms for those 10 minutes; a position held for days was not measured.
5. One process, one thread: a slow RPC or price call blocks every account for that time. Tested with four accounts, not with many.
6. Only market and close orders are on the page. Limit, stop, cancel and set-SL/TP work through `POST /order` (tested) but have no buttons.
7. The vault allows one payout cycle per 5 days on chain. A second `Settle` inside the gap answers with a plain message and the claim
   stays queued.
8. The evaluator reads a price that has not changed for a market's `max_age_secs` (15 s for BTC) as a closed market and refuses orders,
   and it refuses orders outside a market's launch session. A quiet or closed market shows its last price and its `state` says why.
9. Crash recovery covers a kill at any point of the pass flow and with a position open (tested). Not covered: a damaged or deleted log
   file, and two host processes on the same account at once (nothing prevents a second process from being started on another port).
10. The trader cancelling a request (`cancel_pass`) while a decision is open is handled in `reconcile` but was not tested.
11. Not tested: everything a real wallet extension does (Phantom's `signMessage` and `signAndSendTransaction`), any purchase, order or
    journal post on devnet, the 18 non-crypto markets during their sessions, phase 5 to graduation, `hold_account`.

## The human steps on devnet (not run yet: they need a wallet)

Start `scripts/devnet-rehearsal.sh --cluster devnet serve`, open `http://127.0.0.1:8797/` in the browser that holds Phantom (or Bitget),
wallet network Solana devnet. Wallet: the Rehearsal wallet `E3T29izJ…` or a new one. Test tokens only.

| Step | What to press | What it should show |
|---|---|---|
| 1 | Connect wallet | The address top right, the button reads "Connected"; a table with SOL, Test USDC and "Active accounts N of 5". |
| 2 | Get test USDC | "Test USDC sent. Transaction …"; Test USDC rises by 1,000.00; a wallet below 0.05 SOL also gets 0.05 SOL. Refused once the wallet holds 5,000 or more. |
| 3 | Buy (the $2,500 account) | A browser dialog "Buy a $2,500.00 account for $30.12 test USDC (price $30.00 + fee $0.12)", then the wallet's transaction approval; "Purchase sent: …"; after 6 to 15 s "Account to trade" lists "#N · $2,500.00 · phase 1" and Test USDC is 30.12 lower. |
| 4 | Open | Status active, Phase 1 of 5, Closed balance $2,500.00, Journal "seq 0 · chain 0 in sync". |
| 5 | Quantity 0.01, Buy / Long | The wallet asks to sign a message (93 bytes, shown as hex; no funds move); "Order 1 accepted"; within a few seconds a row "BTC long 0.01" with the entry about 0.01% above the mid, Journal "in sync" at seq 3, and a `post_journal` line with an Explorer link under "On-chain transactions". |
| 6 | Close position | Sign again; the row disappears; Closed balance moves by the result minus about $0.40 of spread and commission; the journal seq grows and reads "in sync". |
| 7 | Request pass (only when flat and Closed balance is $2,700.00 or more) | A wallet transaction, then "Evaluator decision: confirmed". Phase 1 pays nothing and phase 2 starts at once. In phase 2 the pass waits one day on devnet; then Finalize (a claim is queued) and Settle payouts (the vault pays $200.00; at most one payout cycle per 5 days). Below the target the wallet's simulation of `request_advance` fails. |

If something reads "posting…" for more than about 20 s, or a "Problem" row appears, copy that row: it is the chain's or the evaluator's
own error text.

## How this relates to setl8-back / setl8-sign

The gateway's `devnet_execution` pipeline (grants, sealed signer, bounded run) is a different, stricter design and stays as it is.
This host is the short path that makes the product usable on devnet today. If the strict pipeline is finished later, this command can
be retired; nothing depends on it.
