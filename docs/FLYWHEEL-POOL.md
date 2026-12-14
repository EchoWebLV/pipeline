# Flywheel pool: fees that follow market cap, with buyback and burn in the swap

`programs/flywheel-pool` is a Pipeline strategy: a constant-product pool between one token
and one quote asset where

- buys and sells each have their own fee,
- each fee can move with the token's market cap (for example 5% at launch falling to 1% at
  10x), and
- a share of every fee buys the token back and burns it inside the swap, with no keeper,
  crank or server.

Everything happens in the strategy program. The router is unchanged.

## The market

Mint 0 is the quote (wrapped SOL, a stablecoin, any SPL or Token-2022 mint) and mint 1 is the
token. A buy is quote in, token out; a sell is token in, quote out. The strategy declares
the quote as the market's fee mint, so Pipeline takes its 0.25% in quote on both sides
(from the input on a buy, from the output on a sell). Only exact-in trades are supported.

The pool owns one vault per mint (its associated token accounts) and records its reserves.
Swaps credit what arrived in the input vault beyond what the pool already accounts for,
capped at what the router sent (`credited_input`), so tokens sent to a vault outside a
swap never move the price.

### Creating and funding a pool

`create_market` takes init data `sha256(params) ‖ params`, where `params` is the
Borsh-encoded `InitParams`:

| Field | Meaning |
|---|---|
| `creator` | The only wallet that can fund the pool |
| `buy_fee` | `{ start_bps, end_bps }` for buys |
| `sell_fee` | `{ start_bps, end_bps }` for sells |
| `mcap_start` | Market cap, in quote base units, at and below which each side pays `start_bps` |
| `mcap_end` | Market cap at and above which each side pays `end_bps` |
| `ema_window_slots` | Slots for the average price to close the whole gap to a new price, 1 to 216,000 |
| `burn_share_bps` | Share of every pool fee that buys back and burns the token, 0 to 10,000 |

The pool's address is `["pool", quote_mint, token_mint, sha256(params)]`. The creator is
one of the parameters, so nobody can take the address of a pool with other parameters, and
nobody but the creator can fund it. The strategy checks the hash against the bytes that
follow it.

The creator funds the pool once with `add_liquidity(quote_amount, token_amount)`, which
sets the opening price. There are no LP shares and no withdrawal: the liquidity stays in the
pool for good. A second call fails with `AlreadyFunded`.

Strategy accounts for `create_market`: quote mint, token mint, quote vault, token vault,
quote token program, token token program, associated token program.

## Fees

Every fee is capped at 10% (`MAX_FEE_BPS = 1,000`) on both ends of both schedules. Separate
buy and sell fees let a creator publish a pool that is cheap to buy and expensive to sell;
the cap keeps the worst case at 10%.

The fee is `ceil(input × fee_bps / 10,000)`, in the input mint. The rest of the input
trades on `x × y = k`: `out = floor(reserve_out × net_in / (reserve_in + net_in))`.

### How the fee follows market cap

For each side:

- at or below `mcap_start` it pays `start_bps`;
- at or above `mcap_end` it pays `end_bps`;
- in between, a straight line, rounded toward `start_bps`.

`start_bps` above `end_bps` gives a fee that falls as the token grows; the other way round
gives one that rises. A schedule with `start_bps == end_bps` is a fixed fee and ignores the
market cap levels (they may then be 0).

Market cap is `token supply × average price`, in quote base units. The supply is read from
the token mint on every quote and swap, so burns lower it straight away.

### The average price

The pool keeps a slot-weighted average of its own price (`ema_price`, Q64.64 quote base
units per token base unit). The first swap of each slot moves it toward the pool price that
swap finds, before its own trade, by `min(elapsed slots, window) / window` of the gap. Later
swaps in the same slot leave it alone.

So a pump inside one transaction, or one slot, can't lower anyone's fee in that slot: a
buy that passes the 10x level and a sell of everything straight after both pay the start
fees. To move the fee, a price has to hold across slots, where anyone can trade against it.
`ema_window_slots = 1` follows the price of the previous slot; larger windows react
slower. With 400 ms slots, 216,000 slots is about a day.

`pipeline_quote` reads the same mint and the clock, so quotes match swaps at any slot as
long as the quoter's clock is set (`Quoter::set_clock`).

A quote holds for the slot it was simulated in. After a trade the average keeps moving
toward the pool price for up to `ema_window_slots` slots, so the fee can change between a
quote and its swap even when nobody else trades. Leave room in `min_amount_out`. On
devnet, with a 10-slot window, a buy quoted at a 4.99% fee landed at 5%, and the router
refused it with `InsufficientOutput` because its minimum was the exact quote.

## Buyback and burn

`burn_share_bps` of every pool fee is spent on burning the token; the rest stays in the
reserves.

- **Buy:** the fee is quote. Right after the trader's trade the pool spends its burn share
  on its own curve, at zero fee, and sets the tokens it bought aside. The whole quote input
  joins the quote reserve.
- **Sell:** the fee is already the token, so the burn share is set aside as it is.

Tokens set aside leave the reserves at once, so the price reflects the buyback in the same
trade. They wait in the token vault as `pending_burn` until a buy burns them.

A buy burns everything pending when the swap's strategy accounts are
`[token vault, token mint (writable)]`. `pipeline_resolve_accounts` returns exactly that for
buys on a pool with a burn share or anything pending, so the SDK and the quoter pass it
without extra work. The router hands strategies the mints read-only among the fixed swap
accounts, but it keeps the writable flag on strategy accounts, and the runtime merges the
two entries for the same address. The tests check this through the router in LiteSVM.

Sells never burn. The token vault is a sell's input vault, and the
[strategy guide](STRATEGY-GUIDE.md) asks strategies to keep a swap's input there until the
swap ends. If a pool's last trades were sells, anyone can call `burn_pending` (pool, token
vault, token mint writable, token program; no signer) to burn what is waiting.

A buy that leaves the mint out, or passes it read-only, still trades and leaves the burn
pending. The pool records `total_burned` and emits a `Burned` event for every burn.

### What a burning buy costs

A writable mint takes a write lock on the mint for that transaction, so burning buys can't
run in parallel with other transactions that touch the same mint in a block. Sells and
buys without the mint don't take that lock.

## Swap accounts

After the router's ten fixed accounts:

| Trade | Strategy accounts |
|---|---|
| Buy, pool burns or has tokens pending | token vault (writable), token mint (writable), then transfer-hook accounts |
| Buy, nothing to burn | token vault (writable), then transfer-hook accounts |
| Sell | quote vault (writable), then transfer-hook accounts |

## Events

- `Trade { pool, buy, amount_in, amount_out, fee_bps, fee, market_cap, set_aside }`
- `Burned { token_mint, amount, total_burned }`

## Tests

`crates/pipeline-tests/tests/flywheel.rs`, 17 cases, run with `cargo test -p pipeline-tests
--test flywheel` after `scripts/build-programs.sh`. Every buy and sell goes through the
router and is checked against a mirror of the strategy's maths and against the quoter,
including the resolved accounts. They cover separate fees, the 10% cap, the parameter hash,
creator-only funding, the fee walking down as the average catches up, a pump and dump in
one slot paying the start fees, fixed schedules, burns on buys (the mint supply falls by
exactly the mirror's amount), sells setting tokens aside for the next buy, buys without the
mint, `burn_pending`, and a pool with no burn share.

## On devnet

The program is deployed at `9wwTpv5D29J4UJ3a8bgfkcTCZpcrqYiuueXnBZ5ZftFF` and registered
with the router, with [`programs/flywheel-pool/metadata.json`](../programs/flywheel-pool/metadata.json)
as its metadata. [`scripts/devnet/flywheel-pool.ts`](../scripts/devnet/flywheel-pool.ts)
pairs a pool with SOL: it wraps devnet SOL, creates a 1B token with a name, a symbol and an
image (Metaplex metadata, created immutable) and revokes its mint authority, creates and
funds the pool in one transaction, trades it through the router and burns what is left with
`burn_pending`. It checks every trade against its own `Trade` event and every change in
supply against the pool's `total_burned`:

```sh
(cd sdk/ts && npm ci && npm run build)
cd scripts/devnet && npm ci
METADATA_URI=https://…/metadata.json node flywheel-pool.ts
```

The run on 2026-12-14 made market `2qj6QQpM4SMBXg2uDRLhSbrQ5v7ZVT5AEtBRfgewtgCZ` for the
token `5r2zoALTFe3mi3xcFr1ewNEW53Uy8ZifSJ4PLTynmqtC` (Flywheel Demo, FLY), with the demo
parameters: buys 5% to 1%, sells 5% to 2%, market cap 0.0625 to 0.625 SOL, a 10-slot window
and half of every fee burned. The amounts are small because the devnet faucet gives little
SOL.

| Trade | Fee | Market cap (SOL) | Tokens burned |
|---|---|---|---|
| Buy, 0.001 SOL | 5% | 0.0625 | 384,844.81 in the swap |
| Sell, 10M tokens | 4.99% | 0.0650 | none; 249,500 set aside |
| Buy, 0.001 SOL | 5% | 0.0636 | 628,829.72 in the swap, the sell's included |
| Buy, 0.05 SOL | 4.98% | 0.0659 | 4,972,786.24 in the swap |
| Buy, 0.001 SOL, after waiting 12 slots | 3.66% | 0.2520 | 70,818.40 in the swap |
| Sell, 10M tokens | 3.97% | 0.2569 | none; 198,500 set aside |
| `burn_pending` | | | 198,500 |

Supply went from 1,000,000,000 to 993,744,220.83 tokens, matching the pool's record.
`pipeline-check --url devnet --market 2qj6QQpM4SMBXg2uDRLhSbrQ5v7ZVT5AEtBRfgewtgCZ` passes
13 checks with no warnings or failures, and skips `exact_out_refund` because the pool is
exact-in only.

## Not covered yet

- Token-2022 tokens and quote mints: the code takes either token program, but the tests
  use SPL Token only.
- `init` in the metadata: the pool's address includes `sha256(params)`, which the metadata
  format's seeds can't describe, so desks can't show a form to create a pool. Pools are
  created with the SDK, as the devnet script does.
- No audit.
