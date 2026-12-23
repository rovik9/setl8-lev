# Live evaluator host (`serve`) — status: WRITTEN, NOT YET COMPILED OR RUN

Written 14 Nov 2026 from a session that could read and edit files but could not build or run anything. Treat every line of
`tools/devnet-rehearsal/src/serve.rs` and `serve_ui.html` as unverified until the first build and the local selftest pass.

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

## How this relates to setl8-back / setl8-sign

The gateway's `devnet_execution` pipeline (grants, sealed signer, bounded run) is a different, stricter design and stays as it is.
This host is the short path that makes the product usable on devnet today. If the strict pipeline is finished later, this command can
be retired; nothing depends on it.
