//! The flywheel-pool strategy through the router: separate buy and sell fees that move
//! with the token's average market cap, the fee cap, creator-only funding, and the share
//! of each fee that buys back and burns the token inside the swap.

mod common;

use common::*;
use pipeline_client::{self as client, pda, AccountMeta, Instruction, Pubkey};
use pipeline_quoter::{MarketView, QuoteRequest, Quoter};
use pipeline_strategy_interface::{fees, TradeMode};
use sha2::{Digest, Sha256};
use solana_keypair::Keypair;
use solana_signer::Signer;

const TOKEN: Pubkey = client::TOKEN_PROGRAM_ID;
const FLYWHEEL_PROGRAM_ID: Pubkey = client::pubkey!("9wwTpv5D29J4UJ3a8bgfkcTCZpcrqYiuueXnBZ5ZftFF");

/// The quote token has 9 decimals, like SOL.
const QUOTE_UNIT: u64 = 1_000_000_000;
/// One billion tokens with 6 decimals.
const SUPPLY: u64 = 1_000_000_000 * 1_000_000;
/// Opening liquidity: 100 quote against 800M tokens.
const QUOTE_LIQUIDITY: u64 = 100 * QUOTE_UNIT;
const TOKEN_LIQUIDITY: u64 = 800_000_000 * 1_000_000;

/// Market cap at the opening price: 100 quote for 800M of 1B tokens prices the supply
/// at 125 quote.
const OPENING_MCAP: u64 = 125 * QUOTE_UNIT;

/// Mirrors the strategy's `FeeSchedule`.
#[derive(borsh::BorshSerialize, Clone, Copy)]
struct FeeSchedule {
    start_bps: u16,
    end_bps: u16,
}

/// Mirrors the strategy's `InitParams`.
#[derive(borsh::BorshSerialize, Clone)]
struct InitParams {
    creator: [u8; 32],
    buy_fee: FeeSchedule,
    sell_fee: FeeSchedule,
    mcap_start: u64,
    mcap_end: u64,
    ema_window_slots: u64,
    burn_share_bps: u16,
}

/// Buys pay 5% falling to 1%, sells 5% falling to 2%, as market cap goes from the
/// opening 125 quote to 1,250 quote (a 10x). The average closes the gap to a new price
/// over 10 slots. Half of every fee buys back and burns the token.
fn params(creator: &Pubkey) -> InitParams {
    InitParams {
        creator: creator.to_bytes(),
        buy_fee: FeeSchedule {
            start_bps: 500,
            end_bps: 100,
        },
        sell_fee: FeeSchedule {
            start_bps: 500,
            end_bps: 200,
        },
        mcap_start: OPENING_MCAP,
        mcap_end: 10 * OPENING_MCAP,
        ema_window_slots: 10,
        burn_share_bps: 5_000,
    }
}

/// Fixed fees: the market cap levels play no part.
fn fixed(creator: &Pubkey, buy_bps: u16, sell_bps: u16) -> InitParams {
    InitParams {
        buy_fee: FeeSchedule {
            start_bps: buy_bps,
            end_bps: buy_bps,
        },
        sell_fee: FeeSchedule {
            start_bps: sell_bps,
            end_bps: sell_bps,
        },
        mcap_start: 0,
        mcap_end: 0,
        ..params(creator)
    }
}

/// `sha256(params) ‖ params`, as `pipeline_init_market` expects.
fn init_data(params: &InitParams) -> Vec<u8> {
    let body = borsh::to_vec(params).unwrap();
    let mut data = Sha256::digest(&body).to_vec();
    data.extend_from_slice(&body);
    data
}

fn pool_pda(quote_mint: &Pubkey, token_mint: &Pubkey, data: &[u8]) -> Pubkey {
    Pubkey::find_program_address(
        &[
            b"pool",
            quote_mint.as_ref(),
            token_mint.as_ref(),
            &data[..32],
        ],
        &FLYWHEEL_PROGRAM_ID,
    )
    .0
}

struct Fly {
    market: Pubkey,
    pool: Pubkey,
    creator: Keypair,
    quote_mint: Pubkey,
    token_mint: Pubkey,
    quote_vault: Pubkey,
    token_vault: Pubkey,
    creator_quote: Pubkey,
    creator_token: Pubkey,
}

fn register(env: &mut Env) {
    if env
        .svm
        .get_account(&pda::strategy(&FLYWHEEL_PROGRAM_ID))
        .is_none()
    {
        env.register(&FLYWHEEL_PROGRAM_ID, "flywheel_pool");
    }
}

/// Creates a market from `make_params(creator)` and `data_of(params)` between two new
/// mints, without funding it. The creator holds the whole token supply and some quote.
fn try_create(
    env: &mut Env,
    make_params: impl FnOnce(&Pubkey) -> InitParams,
    data_of: impl FnOnce(&InitParams) -> Vec<u8>,
) -> Result<Fly, Box<TxResult>> {
    register(env);
    let creator = env.funded_keypair();
    let quote_mint = env.create_mint(&TOKEN, 9, None, None);
    let token_mint = env.create_mint(&TOKEN, 6, None, None);
    let data = data_of(&make_params(&creator.pubkey()));
    let pool = pool_pda(&quote_mint, &token_mint, &data);
    let quote_vault = pda::associated_token(&pool, &quote_mint, &TOKEN);
    let token_vault = pda::associated_token(&pool, &token_mint, &TOKEN);

    let ix = client::create_market(&client::CreateMarket {
        creator: creator.pubkey(),
        strategy_program: FLYWHEEL_PROGRAM_ID,
        market_state: pool,
        market_state_signs: false,
        init_data: data,
        max_creator_lamports: MAX_SETUP_LAMPORTS,
        strategy_accounts: vec![
            AccountMeta::new_readonly(quote_mint, false),
            AccountMeta::new_readonly(token_mint, false),
            AccountMeta::new(quote_vault, false),
            AccountMeta::new(token_vault, false),
            AccountMeta::new_readonly(TOKEN, false),
            AccountMeta::new_readonly(TOKEN, false),
            AccountMeta::new_readonly(client::ASSOCIATED_TOKEN_PROGRAM_ID, false),
        ],
    });
    let result = env.send(&[ix], &[&creator]);
    if result.is_err() {
        return Err(Box::new(result));
    }

    let market = pda::market(&FLYWHEEL_PROGRAM_ID, &pool);
    let payer = env.admin.pubkey();
    env.send(
        &[
            client::init_fee_account(&payer, &market, &quote_mint, &TOKEN),
            client::init_fee_account(&payer, &market, &token_mint, &TOKEN),
        ],
        &[],
    )
    .expect("init fee accounts");

    let creator_quote = env.create_ata(&creator.pubkey(), &quote_mint, &TOKEN);
    let creator_token = env.create_ata(&creator.pubkey(), &token_mint, &TOKEN);
    env.mint_to(&quote_mint, &TOKEN, &creator_quote, 1_000 * QUOTE_UNIT);
    env.mint_to(&token_mint, &TOKEN, &creator_token, SUPPLY);

    Ok(Fly {
        market,
        pool,
        creator,
        quote_mint,
        token_mint,
        quote_vault,
        token_vault,
        creator_quote,
        creator_token,
    })
}

fn add_liquidity_ix(m: &Fly, signer: &Pubkey, quote: u64, token: u64) -> Instruction {
    let mut data = client::instruction_discriminator("add_liquidity").to_vec();
    data.extend_from_slice(&quote.to_le_bytes());
    data.extend_from_slice(&token.to_le_bytes());
    Instruction::new_with_bytes(
        FLYWHEEL_PROGRAM_ID,
        &data,
        vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new(m.pool, false),
            AccountMeta::new(m.creator_quote, false),
            AccountMeta::new(m.creator_token, false),
            AccountMeta::new(m.quote_vault, false),
            AccountMeta::new(m.token_vault, false),
            AccountMeta::new_readonly(m.quote_mint, false),
            AccountMeta::new_readonly(m.token_mint, false),
            AccountMeta::new_readonly(TOKEN, false),
            AccountMeta::new_readonly(TOKEN, false),
        ],
    )
}

/// A funded market on `make_params`.
fn setup_with(env: &mut Env, make_params: impl FnOnce(&Pubkey) -> InitParams) -> Fly {
    let m = try_create(env, make_params, init_data).unwrap_or_else(|_| panic!("create_market"));
    let ix = add_liquidity_ix(&m, &m.creator.pubkey(), QUOTE_LIQUIDITY, TOKEN_LIQUIDITY);
    env.send(&[ix], &[&m.creator]).expect("add_liquidity");
    m
}

fn setup(env: &mut Env) -> Fly {
    setup_with(env, params)
}

/// The pool account's trading state.
struct PoolState {
    quote_reserve: u64,
    token_reserve: u64,
    buy_fee: (u16, u16),
    sell_fee: (u16, u16),
    mcap_start: u64,
    mcap_end: u64,
    ema_window_slots: u64,
    ema_price: u128,
    ema_slot: u64,
    burn_share_bps: u16,
    pending_burn: u64,
    total_burned: u64,
}

fn pool_state(env: &Env, m: &Fly) -> PoolState {
    let data = env.account_data(&m.pool);
    let u64_at = |o: usize| u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
    let u16_at = |o: usize| u16::from_le_bytes(data[o..o + 2].try_into().unwrap());
    // 8 discriminator + 6 pubkeys + the 32-byte parameter hash = 232.
    PoolState {
        quote_reserve: u64_at(232),
        token_reserve: u64_at(240),
        buy_fee: (u16_at(248), u16_at(250)),
        sell_fee: (u16_at(252), u16_at(254)),
        mcap_start: u64_at(256),
        mcap_end: u64_at(264),
        ema_window_slots: u64_at(272),
        ema_price: u128::from_le_bytes(data[280..296].try_into().unwrap()),
        ema_slot: u64_at(296),
        burn_share_bps: u16_at(304),
        pending_burn: u64_at(306),
        total_burned: u64_at(314),
    }
}

/// The pool's `(quote_reserve, token_reserve)`.
fn reserves(env: &Env, m: &Fly) -> (u64, u64) {
    let state = pool_state(env, m);
    (state.quote_reserve, state.token_reserve)
}

fn slot(env: &Env) -> u64 {
    env.svm.get_sysvar::<solana_clock::Clock>().slot
}

fn warp(env: &mut Env, slots: u64) {
    let to = slot(env) + slots;
    env.svm.warp_to_slot(to);
}

fn token_supply(env: &Env, m: &Fly) -> u64 {
    let data = env.account_data(&m.token_mint);
    u64::from_le_bytes(data[36..44].try_into().unwrap())
}

/// Mirrors the strategy's average price as the next swap in this slot will use it.
fn expected_ema(state: &PoolState, slot: u64) -> u128 {
    let ema = state.ema_price;
    if slot <= state.ema_slot {
        return ema;
    }
    let spot = ((state.quote_reserve as u128) << 64) / state.token_reserve as u128;
    let elapsed = (slot - state.ema_slot).min(state.ema_window_slots) as u128;
    let window = state.ema_window_slots as u128;
    if spot >= ema {
        ema + (spot - ema) * elapsed / window
    } else {
        ema - (ema - spot) * elapsed / window
    }
}

/// Mirrors `FeeSchedule::at`.
fn schedule_at((start, end): (u16, u16), mcap: u128, low: u64, high: u64) -> u16 {
    if start == end || mcap <= low as u128 {
        return start;
    }
    if mcap >= high as u128 {
        return end;
    }
    let moved = (start.abs_diff(end) as u128 * (mcap - low as u128) / (high - low) as u128) as u16;
    if end < start {
        start - moved
    } else {
        start + moved
    }
}

/// The market cap and fee the next trade on a side pays.
fn expected_fee(env: &Env, m: &Fly, buy: bool) -> (u128, u16) {
    let state = pool_state(env, m);
    let mcap = (expected_ema(&state, slot(env)) * token_supply(env, m) as u128) >> 64;
    let schedule = if buy { state.buy_fee } else { state.sell_fee };
    (
        mcap,
        schedule_at(schedule, mcap, state.mcap_start, state.mcap_end),
    )
}

/// Mirrors the strategy's pricing: the fee rounds up and comes off the input, the rest
/// trades on x·y = k. Returns `(fee, amount_out)`.
fn price(reserve_in: u64, reserve_out: u64, amount_in: u64, fee_bps: u16) -> (u64, u64) {
    let fee = fees::ceil_bps(amount_in, fee_bps as u64).unwrap();
    let net = (amount_in - fee) as u128;
    let out = reserve_out as u128 * net / (reserve_in as u128 + net);
    (fee, out as u64)
}

fn swap_accounts(
    m: &Fly,
    trader: &Pubkey,
    buy: bool,
    quote: &Pubkey,
    token: &Pubkey,
) -> client::SwapAccounts {
    let (input_mint, output_mint, trader_input, trader_output, input_vault, output_vault) = if buy {
        (
            m.quote_mint,
            m.token_mint,
            *quote,
            *token,
            m.quote_vault,
            m.token_vault,
        )
    } else {
        (
            m.token_mint,
            m.quote_mint,
            *token,
            *quote,
            m.token_vault,
            m.quote_vault,
        )
    };
    client::SwapAccounts {
        trader: *trader,
        strategy_program: FLYWHEEL_PROGRAM_ID,
        market_state: m.pool,
        trader_input,
        trader_output,
        input_vault,
        input_mint,
        output_mint,
        input_token_program: TOKEN,
        output_token_program: TOKEN,
        integrator_fee_account: None,
        strategy_accounts: vec![AccountMeta::new(output_vault, false)],
        input_hook_accounts: vec![],
    }
}

/// A swap paying Pipeline's fee on the market's fee side: the quote, on both sides.
fn swap_ix(
    env: &Env,
    m: &Fly,
    accounts: &client::SwapAccounts,
    args: &client::SwapArgs,
) -> Instruction {
    let side = client::FeeSide::of(&env.market(&m.market), &accounts.output_mint);
    client::swap_with_fee_side(accounts, args, side)
}

struct Trader {
    keypair: Keypair,
    quote: Pubkey,
    token: Pubkey,
}

fn trader(env: &mut Env, m: &Fly, quote: u64) -> Trader {
    let (keypair, quote_account) = env.trader_with(&m.quote_mint, &TOKEN, quote);
    let token = env.create_ata(&keypair.pubkey(), &m.token_mint, &TOKEN);
    Trader {
        keypair,
        quote: quote_account,
        token,
    }
}

// ------------------------------------------------------------------- the quoter

fn quoter_for(env: &Env, m: &Fly) -> Quoter {
    let mut quoter = Quoter::new();
    for (id, name) in [
        (client::PROGRAM_ID, "pipeline"),
        (FLYWHEEL_PROGRAM_ID, "flywheel_pool"),
    ] {
        let elf = std::fs::read(sbf_dir().join(format!("{name}.so"))).unwrap();
        quoter.load_program(id, &elf).unwrap();
    }
    for key in [
        pda::config(),
        m.market,
        m.pool,
        m.quote_mint,
        m.token_mint,
        m.quote_vault,
        m.token_vault,
        pda::fee_account(&m.market, &m.quote_mint, &TOKEN),
        pda::fee_account(&m.market, &m.token_mint, &TOKEN),
    ] {
        if let Some(account) = env.svm.get_account(&key) {
            quoter.set_account(key, account).unwrap();
        }
    }
    let clock: solana_clock::Clock = env.svm.get_sysvar();
    quoter.set_clock(clock.slot, clock.epoch, clock.unix_timestamp);
    quoter
}

/// The strategy accounts a trade needs: the output vault, and on a buy from a pool that
/// burns, the token mint, writable.
fn expected_strategy_accounts(env: &Env, m: &Fly, buy: bool) -> Vec<AccountMeta> {
    if !buy {
        return vec![AccountMeta::new(m.quote_vault, false)];
    }
    let state = pool_state(env, m);
    let mut accounts = vec![AccountMeta::new(m.token_vault, false)];
    if state.burn_share_bps > 0 || state.pending_burn > 0 {
        accounts.push(AccountMeta::new(m.token_mint, false));
    }
    accounts
}

/// The quoter's answer for an exact-in trade, in what the trader keeps (on a sell,
/// Pipeline's fee comes out of the quote the trader receives), and the strategy
/// accounts it resolved.
fn quoted(env: &Env, m: &Fly, buy: bool, amount: u64) -> (u64, Vec<AccountMeta>) {
    let (input_mint, output_mint) = if buy {
        (m.quote_mint, m.token_mint)
    } else {
        (m.token_mint, m.quote_mint)
    };
    let request = QuoteRequest {
        input_mint,
        output_mint,
        mode: TradeMode::ExactIn,
        amount,
        trader: None,
        integrator_fee_bps: 0,
        extra: vec![],
    };
    let view =
        MarketView::from_market(m.market, &env.market(&m.market), vec![TOKEN, TOKEN]).unwrap();
    let mut quoter = quoter_for(env, m);
    let resolved = quoter.resolve_accounts(&view, &request, |_, _| {}).unwrap();
    assert_eq!(resolved, expected_strategy_accounts(env, m, buy));
    let out = quoter.quote(&view, &request, &resolved).unwrap().amount_out;
    (out, resolved)
}

/// What a trade sets aside to burn, mirroring the strategy: half the fee (rounded
/// down) by default; on a buy the pool spends it on its own curve after the trader.
fn set_aside(state: &PoolState, buy: bool, amount: u64, fee: u64, out: u64) -> (u64, u64) {
    let burn_fee = (fee as u128 * state.burn_share_bps as u128 / 10_000) as u64;
    if !buy {
        return (burn_fee, burn_fee);
    }
    let quote_after = (state.quote_reserve + amount - burn_fee) as u128;
    let token_after = (state.token_reserve - out) as u128;
    let bought = token_after * burn_fee as u128 / (quote_after + burn_fee as u128);
    (burn_fee, bought as u64)
}

/// The token vault holds the reserve, what is set aside, and any donations.
fn assert_vault_covers_books(env: &Env, m: &Fly) {
    let state = pool_state(env, m);
    assert!(env.token_balance(&m.token_vault) >= state.token_reserve + state.pending_burn);
}

/// Buys with `amount` quote through the router, with the strategy accounts the quoter
/// resolved, and checks the result against the mirror and the quoter. Returns the
/// tokens received and the fee paid, in bps.
fn buy(env: &mut Env, m: &Fly, t: &Trader, amount: u64) -> (u64, u16) {
    let (_, resolved) = quoted(env, m, true, amount);
    buy_with(env, m, t, amount, resolved)
}

/// A buy with the given strategy accounts. With the writable token mint among them it
/// burns everything set aside; without it the burn waits.
fn buy_with(
    env: &mut Env,
    m: &Fly,
    t: &Trader,
    amount: u64,
    strategy_accounts: Vec<AccountMeta>,
) -> (u64, u16) {
    let (_, fee_bps) = expected_fee(env, m, true);
    let state = pool_state(env, m);
    let supply = token_supply(env, m);
    let (fee, expected) = price(state.quote_reserve, state.token_reserve, amount, fee_bps);
    let (_, bought_back) = set_aside(&state, true, amount, fee, expected);
    assert_eq!(quoted(env, m, true, amount).0, expected, "quoter on a buy");

    let before = env.token_balance(&t.token);
    let mut accounts = swap_accounts(m, &t.keypair.pubkey(), true, &t.quote, &t.token);
    let burns = strategy_accounts.contains(&AccountMeta::new(m.token_mint, false));
    accounts.strategy_accounts = strategy_accounts;
    env.send(
        &[swap_ix(env, m, &accounts, &exact_in(amount, expected))],
        &[&t.keypair],
    )
    .expect("buy");
    let got = env.token_balance(&t.token) - before;
    assert_eq!(got, expected, "buy output");

    // The whole quote input joins the reserve; the trader's tokens and the bought-back
    // tokens leave it.
    let after = pool_state(env, m);
    assert_eq!(
        (after.quote_reserve, after.token_reserve),
        (
            state.quote_reserve + amount,
            state.token_reserve - expected - bought_back
        )
    );
    let waiting = state.pending_burn + bought_back;
    if burns {
        assert_eq!(after.pending_burn, 0);
        assert_eq!(after.total_burned, state.total_burned + waiting);
        assert_eq!(token_supply(env, m), supply - waiting, "burned");
    } else {
        assert_eq!(after.pending_burn, waiting);
        assert_eq!(token_supply(env, m), supply);
    }
    assert_vault_covers_books(env, m);
    (got, fee_bps)
}

/// Sells `amount` tokens through the router. Returns the quote the trader keeps and the
/// fee paid, in bps.
fn sell(env: &mut Env, m: &Fly, t: &Trader, amount: u64) -> (u64, u16) {
    let (_, fee_bps) = expected_fee(env, m, false);
    let state = pool_state(env, m);
    let supply = token_supply(env, m);
    let (fee, out) = price(state.token_reserve, state.quote_reserve, amount, fee_bps);
    let (burn_fee, _) = set_aside(&state, false, amount, fee, out);
    let kept = out - fees::pipeline_fee(out);
    assert_eq!(quoted(env, m, false, amount).0, kept, "quoter on a sell");
    let before = env.token_balance(&t.quote);
    let accounts = swap_accounts(m, &t.keypair.pubkey(), false, &t.quote, &t.token);
    env.send(
        &[swap_ix(env, m, &accounts, &exact_in(amount, kept))],
        &[&t.keypair],
    )
    .expect("sell");
    let got = env.token_balance(&t.quote) - before;
    assert_eq!(got, kept, "sell output");
    // The burn share of the fee leaves the reserve and waits in the vault; a sell never
    // burns.
    let after = pool_state(env, m);
    assert_eq!(
        (after.quote_reserve, after.token_reserve),
        (
            state.quote_reserve - out,
            state.token_reserve + amount - burn_fee
        )
    );
    assert_eq!(after.pending_burn, state.pending_burn + burn_fee);
    assert_eq!(token_supply(env, m), supply);
    assert_vault_covers_books(env, m);
    (got, fee_bps)
}

// ------------------------------------------------------------------------ tests

#[test]
fn market_records_quote_then_token_with_the_quote_as_fee_mint() {
    let mut env = Env::new();
    let m = setup(&mut env);

    let market = env.market(&m.market);
    assert_eq!(market.mints(), &[m.quote_mint, m.token_mint]);
    assert_eq!(&market.vaults[..2], &[m.quote_vault, m.token_vault]);
    assert_eq!(market.fee_mint_index, 0);
    assert!(!market.supports_exact_out);
    assert_eq!(reserves(&env, &m), (QUOTE_LIQUIDITY, TOKEN_LIQUIDITY));
    assert_eq!(env.token_balance(&m.token_vault), TOKEN_LIQUIDITY);
}

#[test]
fn buys_and_sells_pay_their_own_fee() {
    let mut env = Env::new();
    let m = setup_with(&mut env, |c| fixed(c, 500, 200));
    let t = trader(&mut env, &m, 10 * QUOTE_UNIT);

    let (bought, fee) = buy(&mut env, &m, &t, QUOTE_UNIT);
    assert!(bought > 0);
    assert_eq!(fee, 500);
    assert_eq!(sell(&mut env, &m, &t, bought / 2).1, 200);
}

#[test]
fn a_pool_with_one_free_side_trades() {
    let mut env = Env::new();
    let m = setup_with(&mut env, |c| fixed(c, 0, 200));
    let t = trader(&mut env, &m, 10 * QUOTE_UNIT);
    let (bought, fee) = buy(&mut env, &m, &t, QUOTE_UNIT);
    assert_eq!(fee, 0);
    assert_eq!(sell(&mut env, &m, &t, bought).1, 200);
}

#[test]
fn the_fee_follows_the_average_market_cap() {
    let mut env = Env::new();
    let m = setup(&mut env);
    let t = trader(&mut env, &m, 1_000 * QUOTE_UNIT);
    let state = pool_state(&env, &m);
    assert_eq!(
        state.ema_price,
        ((QUOTE_LIQUIDITY as u128) << 64) / TOKEN_LIQUIDITY as u128
    );
    assert_eq!(state.ema_slot, slot(&env));

    // At the opening market cap both sides pay their start fee.
    assert_eq!(
        expected_fee(&env, &m, true),
        (OPENING_MCAP as u128 - 1, 500)
    );
    assert_eq!(buy(&mut env, &m, &t, QUOTE_UNIT).1, 500);

    // A big buy roughly quadruples the price. The average moves only on the first
    // swap of a later slot, so the rest of this slot still pays 5%.
    buy(&mut env, &m, &t, 100 * QUOTE_UNIT);
    assert_eq!(buy(&mut env, &m, &t, QUOTE_UNIT).1, 500);

    // Three slots on, the average has closed 3/10 of the gap: the fee is between the
    // two ends. `buy` checks the exact value against the mirror and the quoter.
    warp(&mut env, 3);
    let (_, fee) = buy(&mut env, &m, &t, QUOTE_UNIT);
    assert!(100 < fee && fee < 500, "fee {fee}");
    let (_, sell_fee) = expected_fee(&env, &m, false);
    assert!(200 < sell_fee && sell_fee < 500, "sell fee {sell_fee}");

    // Push the price past a 10x and wait out the window: both sides reach their end fee.
    buy(&mut env, &m, &t, 300 * QUOTE_UNIT);
    warp(&mut env, 10);
    let (mcap, _) = expected_fee(&env, &m, true);
    assert!(mcap >= 10 * OPENING_MCAP as u128, "mcap {mcap}");
    let (bought, fee) = buy(&mut env, &m, &t, QUOTE_UNIT);
    assert_eq!(fee, 100);
    assert_eq!(sell(&mut env, &m, &t, bought).1, 200);
}

#[test]
fn a_pump_and_dump_inside_one_slot_pays_the_start_fees() {
    let mut env = Env::new();
    let m = setup(&mut env);
    let t = trader(&mut env, &m, 1_000 * QUOTE_UNIT);
    // Buy enough to pass the 10x level, then sell it all back in the same slot.
    let (bought, fee) = buy(&mut env, &m, &t, 300 * QUOTE_UNIT);
    assert_eq!(fee, 500);
    assert_eq!(sell(&mut env, &m, &t, bought).1, 500);
}

#[test]
fn fixed_fees_ignore_market_cap() {
    let mut env = Env::new();
    let m = setup_with(&mut env, |c| fixed(c, 300, 300));
    let t = trader(&mut env, &m, 1_000 * QUOTE_UNIT);
    buy(&mut env, &m, &t, 300 * QUOTE_UNIT);
    warp(&mut env, 100);
    let (bought, fee) = buy(&mut env, &m, &t, QUOTE_UNIT);
    assert_eq!(fee, 300);
    assert_eq!(sell(&mut env, &m, &t, bought).1, 300);
}

#[test]
fn bad_schedules_are_refused() {
    let mut env = Env::new();
    let refused = |env: &mut Env, p: fn(&Pubkey) -> InitParams, error: &str| {
        let failed = try_create(env, p, init_data)
            .err()
            .expect("create_market should fail");
        assert_fails_with(*failed, error);
    };
    // A moving fee needs a market cap range.
    refused(
        &mut env,
        |c| InitParams {
            mcap_end: OPENING_MCAP,
            ..params(c)
        },
        "BadInitData",
    );
    // The window is at least one slot and at most 216,000.
    refused(
        &mut env,
        |c| InitParams {
            ema_window_slots: 0,
            ..params(c)
        },
        "BadInitData",
    );
    refused(
        &mut env,
        |c| InitParams {
            ema_window_slots: 216_001,
            ..params(c)
        },
        "BadInitData",
    );
    // Both ends of a schedule are capped.
    refused(
        &mut env,
        |c| InitParams {
            sell_fee: FeeSchedule {
                start_bps: 100,
                end_bps: 1_001,
            },
            ..params(c)
        },
        "FeeTooHigh",
    );
}

#[test]
fn fees_above_ten_percent_are_refused() {
    let mut env = Env::new();
    for p in [
        (|c: &Pubkey| fixed(c, 500, 1_001)) as fn(&Pubkey) -> InitParams,
        |c| fixed(c, 9_900, 200),
    ] {
        let failed = try_create(&mut env, p, init_data)
            .err()
            .expect("create_market should fail");
        assert_fails_with(*failed, "FeeTooHigh");
    }
    // Exactly 10% is allowed.
    try_create(&mut env, |c| fixed(c, 1_000, 1_000), init_data)
        .unwrap_or_else(|_| panic!("10% is the cap, not over it"));
}

#[test]
fn init_data_must_carry_the_hash_of_its_parameters() {
    let mut env = Env::new();
    let wrong_hash = |p: &InitParams| {
        let mut data = init_data(p);
        data[0] ^= 1;
        data
    };
    let failed = try_create(&mut env, params, wrong_hash)
        .err()
        .expect("create_market should fail");
    // The pool address comes from the claimed hash, so the strategy refuses the data.
    assert_fails_with(*failed, "BadInitData");
}

#[test]
fn only_the_creator_funds_the_pool_and_only_once() {
    let mut env = Env::new();
    let m = try_create(&mut env, params, init_data).unwrap_or_else(|_| panic!("create_market"));

    let stranger = env.funded_keypair();
    let ix = add_liquidity_ix(&m, &stranger.pubkey(), QUOTE_LIQUIDITY, TOKEN_LIQUIDITY);
    assert_fails_with(env.send(&[ix], &[&stranger]), "ConstraintHasOne");

    let one_sided = add_liquidity_ix(&m, &m.creator.pubkey(), 0, TOKEN_LIQUIDITY);
    assert_fails_with(env.send(&[one_sided], &[&m.creator]), "OneSidedDeposit");

    let ix = add_liquidity_ix(&m, &m.creator.pubkey(), QUOTE_LIQUIDITY, TOKEN_LIQUIDITY);
    env.send(&[ix], &[&m.creator]).expect("add_liquidity");
    let again = add_liquidity_ix(&m, &m.creator.pubkey(), 1, 1);
    assert_fails_with(env.send(&[again], &[&m.creator]), "AlreadyFunded");
}

#[test]
fn an_unfunded_pool_and_exact_out_are_refused() {
    let mut env = Env::new();
    let m = try_create(&mut env, params, init_data).unwrap_or_else(|_| panic!("create_market"));
    let t = trader(&mut env, &m, 10 * QUOTE_UNIT);
    let accounts = swap_accounts(&m, &t.keypair.pubkey(), true, &t.quote, &t.token);
    assert_fails_with(
        env.send(
            &[swap_ix(&env, &m, &accounts, &exact_in(QUOTE_UNIT, 0))],
            &[&t.keypair],
        ),
        "InsufficientLiquidity",
    );

    let ix = add_liquidity_ix(&m, &m.creator.pubkey(), QUOTE_LIQUIDITY, TOKEN_LIQUIDITY);
    env.send(&[ix], &[&m.creator]).expect("add_liquidity");
    let exact_out = client::SwapArgs {
        mode: TradeMode::ExactOut,
        amount_in: QUOTE_UNIT,
        amount_out: 1_000,
        ..exact_in(0, 0)
    };
    assert_fails_with(
        env.send(&[swap_ix(&env, &m, &accounts, &exact_out)], &[&t.keypair]),
        "ExactOutUnsupported",
    );
}

#[test]
fn tokens_sent_straight_to_a_vault_do_not_move_the_price() {
    let mut env = Env::new();
    let m = setup(&mut env);
    // A donation to the token vault, outside any swap.
    let ix = spl_token_interface::instruction::transfer(
        &TOKEN,
        &m.creator_token,
        &m.token_vault,
        &m.creator.pubkey(),
        &[],
        1_000_000,
    )
    .unwrap();
    env.send(&[ix], &[&m.creator]).expect("donation");
    assert_eq!(reserves(&env, &m), (QUOTE_LIQUIDITY, TOKEN_LIQUIDITY));

    let t = trader(&mut env, &m, 10 * QUOTE_UNIT);
    let (bought, _) = buy(&mut env, &m, &t, QUOTE_UNIT);
    // A sell credits only what the router sent, not the donation.
    sell(&mut env, &m, &t, bought);
}

fn burn_pending_ix(m: &Fly) -> Instruction {
    Instruction::new_with_bytes(
        FLYWHEEL_PROGRAM_ID,
        &client::instruction_discriminator("burn_pending"),
        vec![
            AccountMeta::new(m.pool, false),
            AccountMeta::new(m.token_vault, false),
            AccountMeta::new(m.token_mint, false),
            AccountMeta::new_readonly(TOKEN, false),
        ],
    )
}

#[test]
fn a_buy_buys_back_and_burns_inside_the_swap() {
    let mut env = Env::new();
    // A fixed 5% buy fee, all of it spent on burning.
    let m = setup_with(&mut env, |c| InitParams {
        burn_share_bps: 10_000,
        ..fixed(c, 500, 500)
    });
    let t = trader(&mut env, &m, 100 * QUOTE_UNIT);
    // `buy` passes the writable token mint the quoter resolved and checks that the
    // supply fell by exactly what the pool bought back with the 0.5 quote fee.
    buy(&mut env, &m, &t, 10 * QUOTE_UNIT);
    let state = pool_state(&env, &m);
    assert!(state.total_burned > 0);
    assert_eq!(token_supply(&env, &m), SUPPLY - state.total_burned);
    assert_eq!(env.token_balance(&m.token_vault), state.token_reserve);
}

#[test]
fn sells_set_the_burn_aside_and_the_next_buy_burns_it() {
    let mut env = Env::new();
    let m = setup(&mut env);
    let t = trader(&mut env, &m, 100 * QUOTE_UNIT);
    let (bought, _) = buy(&mut env, &m, &t, 10 * QUOTE_UNIT);
    let burned_by_buy = pool_state(&env, &m).total_burned;

    sell(&mut env, &m, &t, bought / 2);
    sell(&mut env, &m, &t, bought / 4);
    let waiting = pool_state(&env, &m).pending_burn;
    assert!(waiting > 0);
    // The next buy asks for the mint because something is waiting, and burns it all.
    buy(&mut env, &m, &t, QUOTE_UNIT);
    let state = pool_state(&env, &m);
    assert_eq!(state.pending_burn, 0);
    assert!(state.total_burned > burned_by_buy + waiting);
    assert_eq!(token_supply(&env, &m), SUPPLY - state.total_burned);
}

#[test]
fn a_buy_without_the_mint_trades_and_anyone_can_burn_later() {
    let mut env = Env::new();
    let m = setup(&mut env);
    let t = trader(&mut env, &m, 100 * QUOTE_UNIT);
    // Only the output vault: no write lock on the mint, so no burn in this swap.
    buy_with(
        &mut env,
        &m,
        &t,
        10 * QUOTE_UNIT,
        vec![AccountMeta::new(m.token_vault, false)],
    );
    // A read-only mint doesn't burn either; it is passed on as a hook account.
    buy_with(
        &mut env,
        &m,
        &t,
        QUOTE_UNIT,
        vec![
            AccountMeta::new(m.token_vault, false),
            AccountMeta::new_readonly(m.token_mint, false),
        ],
    );
    let waiting = pool_state(&env, &m).pending_burn;
    assert!(waiting > 0);
    assert_eq!(token_supply(&env, &m), SUPPLY);

    // `burn_pending` needs no signer beyond the fee payer.
    env.send(&[burn_pending_ix(&m)], &[]).expect("burn_pending");
    let state = pool_state(&env, &m);
    assert_eq!((state.pending_burn, state.total_burned), (0, waiting));
    assert_eq!(token_supply(&env, &m), SUPPLY - waiting);
    assert_fails_with(env.send(&[burn_pending_ix(&m)], &[]), "NothingToBurn");
}

#[test]
fn a_pool_without_a_burn_share_never_asks_for_the_mint() {
    let mut env = Env::new();
    let m = setup_with(&mut env, |c| InitParams {
        burn_share_bps: 0,
        ..params(c)
    });
    let t = trader(&mut env, &m, 100 * QUOTE_UNIT);
    // `quoted` checks the resolved accounts: only the output vault.
    let (bought, _) = buy(&mut env, &m, &t, 10 * QUOTE_UNIT);
    sell(&mut env, &m, &t, bought);
    let state = pool_state(&env, &m);
    assert_eq!((state.pending_burn, state.total_burned), (0, 0));
    assert_eq!(token_supply(&env, &m), SUPPLY);
}

#[test]
fn a_burn_share_above_the_whole_fee_is_refused() {
    let mut env = Env::new();
    let failed = try_create(
        &mut env,
        |c| InitParams {
            burn_share_bps: 10_001,
            ..params(c)
        },
        init_data,
    )
    .err()
    .expect("create_market should fail");
    assert_fails_with(*failed, "BadInitData");
}
