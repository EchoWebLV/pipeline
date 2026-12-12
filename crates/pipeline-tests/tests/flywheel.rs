//! The flywheel-pool strategy through the router: separate buy and sell fees, the fee
//! cap, and creator-only funding.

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

/// Mirrors the strategy's `InitParams`.
#[derive(borsh::BorshSerialize, Clone)]
struct InitParams {
    creator: [u8; 32],
    buy_fee_bps: u16,
    sell_fee_bps: u16,
}

fn params(creator: &Pubkey) -> InitParams {
    InitParams {
        creator: creator.to_bytes(),
        buy_fee_bps: 500,
        sell_fee_bps: 200,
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

/// The pool's `(quote_reserve, token_reserve)`.
fn reserves(env: &Env, m: &Fly) -> (u64, u64) {
    let data = env.account_data(&m.pool);
    let at = |o: usize| u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
    // 8 discriminator + 6 pubkeys + the 32-byte parameter hash = 232.
    (at(232), at(240))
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

/// The quoter's answer for an exact-in trade, in what the trader keeps: on a sell,
/// Pipeline's fee comes out of the quote the trader receives.
fn quoted(env: &Env, m: &Fly, buy: bool, amount: u64) -> u64 {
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
    quoter.quote(&view, &request, &resolved).unwrap().amount_out
}

/// Buys with `amount` quote through the router and checks the result against the
/// mirror and the quoter. Returns the tokens received.
fn buy(env: &mut Env, m: &Fly, t: &Trader, amount: u64, fee_bps: u16) -> u64 {
    let (quote_reserve, token_reserve) = reserves(env, m);
    let (_, expected) = price(quote_reserve, token_reserve, amount, fee_bps);
    assert_eq!(quoted(env, m, true, amount), expected, "quoter on a buy");
    let before = env.token_balance(&t.token);
    let accounts = swap_accounts(m, &t.keypair.pubkey(), true, &t.quote, &t.token);
    env.send(
        &[swap_ix(env, m, &accounts, &exact_in(amount, expected))],
        &[&t.keypair],
    )
    .expect("buy");
    let got = env.token_balance(&t.token) - before;
    assert_eq!(got, expected, "buy output");
    // The whole input, fee included, joins the quote reserve.
    assert_eq!(
        reserves(env, m),
        (quote_reserve + amount, token_reserve - expected)
    );
    got
}

/// Sells `amount` tokens through the router. Returns the quote the trader keeps.
fn sell(env: &mut Env, m: &Fly, t: &Trader, amount: u64, fee_bps: u16) -> u64 {
    let (quote_reserve, token_reserve) = reserves(env, m);
    let (_, out) = price(token_reserve, quote_reserve, amount, fee_bps);
    let kept = out - fees::pipeline_fee(out);
    assert_eq!(quoted(env, m, false, amount), kept, "quoter on a sell");
    let before = env.token_balance(&t.quote);
    let accounts = swap_accounts(m, &t.keypair.pubkey(), false, &t.quote, &t.token);
    env.send(
        &[swap_ix(env, m, &accounts, &exact_in(amount, kept))],
        &[&t.keypair],
    )
    .expect("sell");
    let got = env.token_balance(&t.quote) - before;
    assert_eq!(got, kept, "sell output");
    assert_eq!(
        reserves(env, m),
        (quote_reserve - out, token_reserve + amount)
    );
    got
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
    let m = setup(&mut env);
    let t = trader(&mut env, &m, 10 * QUOTE_UNIT);

    // 5% on the buy, 2% on the sell (see `params`).
    let bought = buy(&mut env, &m, &t, QUOTE_UNIT, 500);
    assert!(bought > 0);
    sell(&mut env, &m, &t, bought / 2, 200);
}

#[test]
fn a_pool_with_one_free_side_trades() {
    let mut env = Env::new();
    let m = setup_with(&mut env, |c| InitParams {
        buy_fee_bps: 0,
        ..params(c)
    });
    let t = trader(&mut env, &m, 10 * QUOTE_UNIT);
    let bought = buy(&mut env, &m, &t, QUOTE_UNIT, 0);
    sell(&mut env, &m, &t, bought, 200);
}

#[test]
fn fees_above_ten_percent_are_refused() {
    let mut env = Env::new();
    for p in [
        (|c: &Pubkey| InitParams {
            sell_fee_bps: 1_001,
            ..params(c)
        }) as fn(&Pubkey) -> InitParams,
        |c| InitParams {
            buy_fee_bps: 9_900,
            ..params(c)
        },
    ] {
        let failed = try_create(&mut env, p, init_data)
            .err()
            .expect("create_market should fail");
        assert_fails_with(*failed, "FeeTooHigh");
    }
    // Exactly 10% is allowed.
    try_create(
        &mut env,
        |c| InitParams {
            buy_fee_bps: 1_000,
            sell_fee_bps: 1_000,
            ..params(c)
        },
        init_data,
    )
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
    let bought = buy(&mut env, &m, &t, QUOTE_UNIT, 500);
    // A sell credits only what the router sent, not the donation.
    sell(&mut env, &m, &t, bought, 200);
}
