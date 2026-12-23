# Live evaluator host (`serve`) — status: BUILT, PASSES THE LOCAL SELFTEST JOURNEY; ON DEVNET ONLY THE READ-ONLY CHECKS WERE RUN

Written 14 Nov 2026 in a session that could not build or run anything. Built and run on 15 Nov 2026 (branch `live-host`).

| What | Result | Evidence |
|---|---|---|
| Build, unit tests, clippy | PASS | `cargo build --release --offline`, `cargo test --release --offline --locked` (66 passed, 1 ignored, the five `serve::tests` among them), `cargo clippy --offline --locked --all-targets -- -D warnings` |
| The whole loop on the local validator | PASS, 43 of 43 checks | `node tools/devnet-rehearsal/smoke/journey.mjs`, exit 0; full output with every signature in `handover/live-host-selftest.txt` |
| Devnet, without a wallet | PASS (read-only) | `/health` (devnet genesis, the deployed program ids, the evaluator key equals `config.evaluator` read from the chain), `/markets`, `/tiers`, the page in a headless browser |
| Devnet, a real wallet buying and trading | NOT RUN | needs a human wallet; steps below |

What the local journey proved (a trader key generated in memory, the selftest program build with a 90 s pass delay): faucet; `open_account`
from the transaction the host builds for the wallet (`Transaction.from` reads it: legacy, trader as fee payer, one empty signature slot);
a signed 93-byte market order -> fill -> `post_journal` on chain about 2 s later; close above +8%; `request_advance` + `/pass` in phase 1
(phase 2 starts) and in phase 2 (the pass waits); `/finalize` refused with 6023 `PassDelayNotElapsed`, then accepted after the delay
(phase 3, a claim); `/settle` pays exactly 200.000000 test USDC; refusals (`BadSignature`, `BadNonce`, no fresh price after 4.5 s of feed
silence); `kill -9` of the host with a position open and a restart (same seq and head, position there, the journal continues);
a static-floor breach posts `report_fail` and the account shows failed.

What was assumed when the code was written, and what turned out:

| Assumption | Outcome |
|---|---|
| The code compiles | It did, as written. One clippy finding fixed (`is_multiple_of`). |
| `PASS_REQUESTED = 1`, `PASS_CONFIRMED = 2` | Correct; now imported from `setl8_lev_trading::constants` (they are public). |
| Evaluator and `Rehearsal` signatures and visibility | All correct as used; nothing changed. |
| `ureq` 2.x `send_json` / `into_json` | Correct (the price stub and the real endpoint both answer). |
| The wallet transaction deserializes with `solanaWeb3.Transaction.from` | Correct (checked in the journey for `open_account` and `request_advance`). |
| A batch may need more than 200,000 CU | Not in this run: `post_journal` at most 82,551 CU, `report_fail` 131,861 CU (the measured worst cases in `cu-runtime.json` are also below 200,000). No compute-budget instruction was added. |
| The price proofs with each market's real source are accepted | Yes on the local build (source 2 for BTC, `SETL8_LIVE_MOCK_PROOFS` not set). |

How to run it:

```
# local (no devnet, no wallet); COPYFILE_DISABLE=1 is needed on this Mac or the validator refuses its own genesis archive
COPYFILE_DISABLE=1 scripts/devnet-rehearsal.sh selftest start
scripts/devnet-rehearsal.sh selftest run --only S0,S1      # the vault, the config, the markets, the rule set: `serve` needs them
node tools/devnet-rehearsal/smoke/journey.mjs               # starts its own price stub and its own `serve`, about 4 minutes
scripts/devnet-rehearsal.sh selftest stop

# devnet
scripts/devnet-rehearsal.sh --cluster devnet serve          # then open http://127.0.0.1:8797/
```

With the demo stack: `~/Documents/setl8-integration/demo-up.sh live-host` starts only this host (pid and start identity recorded, the
RPC URL never printed or stored), `demo-down.sh live-host` stops it, `demo-up.sh status` and `demo-preflight.sh` show it (INFO). The
front shows an external link "Live devnet terminal" on `/my-account` and in the landing footer only when it is built or started with
`VITE_LIVE_HOST_URL=http://127.0.0.1:8797/`.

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

## Honest limits (say these out loud when showing it)

1. Prices are real Hyperliquid mid prices from one public endpoint. The on-chain `PriceProof` is not a signed oracle update: the
   deployed devnet build checks its shape only. Markets whose launch symbol is not a Hyperliquid coin have no price here and cannot trade.
2. The server has no login and signs with the evaluator and keeper keys. It refuses to bind anything but loopback. Devnet only.
3. An account whose journal already has entries this server did not write (seq > 0 with no local log) cannot be adopted.
4. The input log grows while a position is open (a few lines per second). No rotation yet.
5. One process, one thread: a slow RPC call blocks every account for that time. Fine for a handful of accounts, not for 1,000.
6. Only market and close orders are on the page. The server accepts every intent kind the evaluator accepts.
7. The vault heartbeat has a fixed 5-day minimum gap on chain, so `Settle` works at most once per 5 days on devnet.
8. Recovery replays the whole log through the evaluator on first access of an account; a long log makes that first access slow.
9. Found on 15 Nov: the evaluator reads a price that has not changed for a market's `max_age_secs` (15 s for BTC) as a closed market
   and refuses orders (`MarketClosed`). BTC, ETH and SOL move every second on the feed; a quiet market would stop trading here.
10. On devnet (15 Nov) the feed has a price for BTC, ETH and SOL only. The other 18 launch symbols (GOLD, SILVER, WTIOIL, BRENTOIL, SPY,
    QQQ and the twelve `xyz:` symbols) have none and cannot be traded on this host.
11. Not handled, not tested: the host dies after `confirm_pass` or `finalize_pass` landed on chain but before its log line was written.
    After a restart the evaluator of that account is still frozen in the old phase while the chain moved on; the account cannot trade
    here again. (A kill with a position open, and between orders, is tested and recovers.)
12. Not tested: `reject_pass` through `/pass`, limit/stop/cancel/set_sl_tp orders, the 5-minute heartbeat batch, more than one account
    at once, a second `Settle`, and everything a real wallet extension does (Phantom's `signMessage` and `signAndSendTransaction`).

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
