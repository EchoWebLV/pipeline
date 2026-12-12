//! Flywheel pool: a constant-product strategy for Pipeline with its own buy and sell fees.
//!
//! A pool trades one token against one quote asset (wrapped SOL, a stablecoin). Mint 0
//! is the quote and mint 1 is the token, so a buy is quote in, token out, and a sell is
//! token in, quote out. Pipeline takes its own 0.25% in the quote (the market's fee
//! mint).
//!
//! The pool fee comes off the input and is set separately for each side at creation. It
//! stays in the pool's reserves. Fees are capped at [`MAX_FEE_BPS`] so a creator can't
//! publish a pool that is free to buy and impossible to sell.
//!
//! The creator funds the pool once with `add_liquidity`. There are no LP shares and no
//! withdrawal, so the liquidity stays in the pool for good. The pool's address includes a
//! hash of its parameters, which include the creator, so nobody can take the address of
//! a pool with other parameters or fund it first at a different price.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::program::{invoke_signed, set_return_data};
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};
use pipeline_strategy_interface::{self as psi, fees, seeds as pipeline_seeds, TradeMode};
use solana_sha256_hasher::hash;

declare_id!("9wwTpv5D29J4UJ3a8bgfkcTCZpcrqYiuueXnBZ5ZftFF");

/// The highest fee either side may charge: 10%.
pub const MAX_FEE_BPS: u16 = 1_000;
/// Mint indices in the market.
pub const QUOTE: u8 = 0;
pub const TOKEN: u8 = 1;

#[program]
pub mod flywheel_pool {
    use super::*;

    /// Called by the Pipeline router from `create_market`. `data` is the SHA-256 of the
    /// Borsh-encoded [`InitParams`], followed by those bytes. The hash is part of the
    /// pool's address.
    pub fn pipeline_init_market(ctx: Context<InitMarket>, data: Vec<u8>) -> Result<()> {
        let params = InitParams::decode(&data)?;
        params.validate()?;

        let pool_key = ctx.accounts.pool.key();
        let expected_signer = pipeline_market_signer(&pool_key);
        require_keys_eq!(
            ctx.accounts.market_signer.key(),
            expected_signer,
            FlywheelError::NotPipeline
        );

        let pool = &mut ctx.accounts.pool;
        pool.quote_mint = ctx.accounts.quote_mint.key();
        pool.token_mint = ctx.accounts.token_mint.key();
        pool.quote_vault = ctx.accounts.quote_vault.key();
        pool.token_vault = ctx.accounts.token_vault.key();
        pool.creator = params.creator;
        pool.market_signer = expected_signer;
        pool.params_hash = data[..32].try_into().unwrap();
        pool.quote_reserve = 0;
        pool.token_reserve = 0;
        pool.buy_fee_bps = params.buy_fee_bps;
        pool.sell_fee_bps = params.sell_fee_bps;
        pool.bump = ctx.bumps.pool;
        Ok(())
    }

    pub fn pipeline_market_info(ctx: Context<MarketInfoAccounts>) -> Result<()> {
        let pool = &ctx.accounts.pool;
        let info = psi::MarketInfo {
            mints: vec![pool.quote_mint.to_bytes(), pool.token_mint.to_bytes()],
            vaults: vec![pool.quote_vault.to_bytes(), pool.token_vault.to_bytes()],
            supports_exact_out: false,
        };
        // Pipeline takes its fee in the quote on both sides.
        set_return_data(&psi::encode_market_info(&info, Some(QUOTE)));
        Ok(())
    }

    /// A swap needs one strategy account: the output vault.
    pub fn pipeline_resolve_accounts(
        ctx: Context<ReadTrade>,
        request: psi::ResolveRequest,
    ) -> Result<()> {
        let pool = &ctx.accounts.pool;
        let side = Side::of(&request.trade)?;
        let result = psi::ResolveResult {
            accounts: vec![psi::AccountRef {
                address: pool.output_vault(side).to_bytes(),
                writable: true,
            }],
            complete: true,
        };
        set_return_data(&borsh_encode(&result)?);
        Ok(())
    }

    pub fn pipeline_quote(ctx: Context<ReadTrade>, request: psi::TradeRequest) -> Result<()> {
        let side = Side::of(&request)?;
        let trade = ctx.accounts.pool.price(side, request.amount)?;
        let quote = psi::QuoteResult {
            amount_in: request.amount,
            amount_out: trade.amount_out,
        };
        set_return_data(&borsh_encode(&quote)?);
        Ok(())
    }

    /// Remaining accounts: the output vault, then any transfer-hook accounts.
    pub fn pipeline_swap<'info>(
        ctx: Context<'info, SwapAccounts<'info>>,
        request: psi::SwapRequest,
    ) -> Result<()> {
        let pool = &ctx.accounts.pool;
        require_keys_eq!(
            ctx.accounts.market_signer.key(),
            pool.market_signer,
            FlywheelError::NotPipeline
        );
        let side = Side::of(&request.trade)?;
        require_keys_eq!(
            ctx.accounts.input_vault.key(),
            pool.input_vault(side),
            FlywheelError::WrongAccount
        );
        let output_vault = ctx
            .remaining_accounts
            .first()
            .ok_or(FlywheelError::WrongAccount)?;
        require_keys_eq!(
            output_vault.key(),
            pool.output_vault(side),
            FlywheelError::WrongAccount
        );
        let hook_accounts = &ctx.remaining_accounts[1..];

        // Credit what arrived beyond what the vault already accounts for, capped at what
        // the router sent, so tokens sent to the vault earlier count as donations.
        let vault_balance = token_balance(&ctx.accounts.input_vault.to_account_info())?;
        let credited =
            psi::credited_input(vault_balance, pool.accounted(side), request.amount_sent);
        let trade = pool.price(side, credited)?;

        if trade.amount_out > 0 {
            let bump = [pool.bump];
            let seeds = pool.signer_seeds(&bump);
            transfer_checked(
                &ctx.accounts.output_token_program.to_account_info(),
                output_vault,
                &ctx.accounts.output_mint.to_account_info(),
                &ctx.accounts.trader_output.to_account_info(),
                &ctx.accounts.pool.to_account_info(),
                hook_accounts,
                trade.amount_out,
                ctx.accounts.output_mint.decimals,
                &[&seeds],
            )?;
        }

        // Reserves move by the trade itself, never from vault balances.
        ctx.accounts.pool.apply(side, &trade);
        emit!(Trade {
            pool: ctx.accounts.pool.key(),
            buy: side == Side::Buy,
            amount_in: credited,
            amount_out: trade.amount_out,
            fee_bps: trade.fee_bps,
            fee: trade.fee,
        });
        Ok(())
    }

    /// Custom action: the creator funds the pool, once, with both sides. This sets the
    /// opening price. Remaining accounts are transfer-hook accounts.
    pub fn add_liquidity<'info>(
        ctx: Context<'info, AddLiquidity<'info>>,
        quote_amount: u64,
        token_amount: u64,
    ) -> Result<()> {
        let accounts = &ctx.accounts;
        require!(
            accounts.pool.quote_reserve == 0 && accounts.pool.token_reserve == 0,
            FlywheelError::AlreadyFunded
        );
        require!(
            quote_amount > 0 && token_amount > 0,
            FlywheelError::OneSidedDeposit
        );
        // Credit what arrived, so tokens donated to the vaults earlier don't move the
        // opening price.
        let mut arrived = [0u64; 2];
        for (i, (from, mint, vault, program, amount)) in [
            (
                &accounts.creator_quote,
                &accounts.quote_mint,
                &accounts.quote_vault,
                &accounts.quote_token_program,
                quote_amount,
            ),
            (
                &accounts.creator_token,
                &accounts.token_mint,
                &accounts.token_vault,
                &accounts.token_token_program,
                token_amount,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let before = token_balance(&vault.to_account_info())?;
            transfer_checked(
                &program.to_account_info(),
                &from.to_account_info(),
                &mint.to_account_info(),
                &vault.to_account_info(),
                &accounts.creator.to_account_info(),
                ctx.remaining_accounts,
                amount,
                mint.decimals,
                &[],
            )?;
            arrived[i] = token_balance(&vault.to_account_info())? - before;
        }
        require!(
            arrived[0] > 0 && arrived[1] > 0,
            FlywheelError::OneSidedDeposit
        );
        let pool = &mut ctx.accounts.pool;
        pool.quote_reserve = arrived[0];
        pool.token_reserve = arrived[1];
        Ok(())
    }
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug)]
pub struct InitParams {
    /// The only account that can fund the pool.
    pub creator: Pubkey,
    /// Fee on buys (quote in, token out), in basis points of the input.
    pub buy_fee_bps: u16,
    /// Fee on sells (token in, quote out), in basis points of the input.
    pub sell_fee_bps: u16,
}

impl InitParams {
    /// Decodes `hash ‖ params` and checks the hash.
    fn decode(data: &[u8]) -> Result<Self> {
        require!(data.len() > 32, FlywheelError::BadInitData);
        let (claimed, body) = data.split_at(32);
        require!(hash(body).to_bytes() == claimed, FlywheelError::BadInitData);
        InitParams::try_from_slice(body).map_err(|_| error!(FlywheelError::BadInitData))
    }

    fn validate(&self) -> Result<()> {
        require!(
            self.creator != Pubkey::default(),
            FlywheelError::BadInitData
        );
        require!(
            self.buy_fee_bps <= MAX_FEE_BPS && self.sell_fee_bps <= MAX_FEE_BPS,
            FlywheelError::FeeTooHigh
        );
        Ok(())
    }
}

#[account]
#[derive(InitSpace)]
pub struct Pool {
    pub quote_mint: Pubkey,
    pub token_mint: Pubkey,
    pub quote_vault: Pubkey,
    pub token_vault: Pubkey,
    pub creator: Pubkey,
    /// The Pipeline market PDA allowed to call `pipeline_swap`.
    pub market_signer: Pubkey,
    /// SHA-256 of the Borsh-encoded [`InitParams`]; part of the pool's seeds.
    pub params_hash: [u8; 32],
    pub quote_reserve: u64,
    pub token_reserve: u64,
    pub buy_fee_bps: u16,
    pub sell_fee_bps: u16,
    pub bump: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    /// Quote in, token out.
    Buy,
    /// Token in, quote out.
    Sell,
}

impl Side {
    fn of(trade: &psi::TradeRequest) -> Result<Side> {
        require!(
            trade.mode == TradeMode::ExactIn,
            FlywheelError::ExactOutUnsupported
        );
        match (trade.input_index, trade.output_index) {
            (QUOTE, TOKEN) => Ok(Side::Buy),
            (TOKEN, QUOTE) => Ok(Side::Sell),
            _ => err!(FlywheelError::WrongAccount),
        }
    }
}

/// The outcome of a trade, computed the same way for quotes and swaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Priced {
    pub fee_bps: u16,
    /// Pool fee, in the input mint. Stays in the pool.
    pub fee: u64,
    /// Input that trades on the curve after the fee.
    pub net_in: u64,
    pub amount_out: u64,
}

impl Pool {
    fn signer_seeds<'a>(&'a self, bump: &'a [u8]) -> [&'a [u8]; 5] {
        [
            b"pool",
            self.quote_mint.as_ref(),
            self.token_mint.as_ref(),
            &self.params_hash,
            bump,
        ]
    }

    fn input_vault(&self, side: Side) -> Pubkey {
        match side {
            Side::Buy => self.quote_vault,
            Side::Sell => self.token_vault,
        }
    }

    fn output_vault(&self, side: Side) -> Pubkey {
        match side {
            Side::Buy => self.token_vault,
            Side::Sell => self.quote_vault,
        }
    }

    /// `(reserve_in, reserve_out)` for a side.
    fn reserves(&self, side: Side) -> (u64, u64) {
        match side {
            Side::Buy => (self.quote_reserve, self.token_reserve),
            Side::Sell => (self.token_reserve, self.quote_reserve),
        }
    }

    /// Everything the input vault holds on the pool's books.
    fn accounted(&self, side: Side) -> u64 {
        self.reserves(side).0
    }

    fn fee_bps(&self, side: Side) -> u16 {
        match side {
            Side::Buy => self.buy_fee_bps,
            Side::Sell => self.sell_fee_bps,
        }
    }

    /// The single pricing function behind `pipeline_quote` and `pipeline_swap`.
    fn price(&self, side: Side, amount_in: u64) -> Result<Priced> {
        let (reserve_in, reserve_out) = self.reserves(side);
        require!(
            reserve_in > 0 && reserve_out > 0,
            FlywheelError::InsufficientLiquidity
        );
        let fee_bps = self.fee_bps(side);
        let fee = fees::ceil_bps(amount_in, fee_bps as u64).ok_or(FlywheelError::MathOverflow)?;
        let net_in = amount_in - fee;
        Ok(Priced {
            fee_bps,
            fee,
            net_in,
            amount_out: out_given_in(reserve_in, reserve_out, net_in),
        })
    }

    /// Moves the reserves by a priced trade. The whole input, fee included, joins the
    /// input reserve.
    fn apply(&mut self, side: Side, trade: &Priced) {
        let (reserve_in, reserve_out) = self.reserves(side);
        let reserve_in = reserve_in + trade.net_in + trade.fee;
        let reserve_out = reserve_out - trade.amount_out;
        match side {
            Side::Buy => {
                self.quote_reserve = reserve_in;
                self.token_reserve = reserve_out;
            }
            Side::Sell => {
                self.token_reserve = reserve_in;
                self.quote_reserve = reserve_out;
            }
        }
    }
}

/// `floor(reserve_out × amount_in / (reserve_in + amount_in))`. Always below
/// `reserve_out`, so the pool never empties.
pub fn out_given_in(reserve_in: u64, reserve_out: u64, amount_in: u64) -> u64 {
    let denominator = reserve_in as u128 + amount_in as u128;
    if denominator == 0 {
        return 0;
    }
    (mul_div(reserve_out as u128, amount_in as u128, denominator).0) as u64
}

/// `a × b / d` as (quotient, remainder), with a 256-bit product so large pools and
/// trades can't overflow. The quotient saturates at `u128::MAX`; `d` must not be 0.
fn mul_div(a: u128, b: u128, d: u128) -> (u128, u128) {
    let mask = u64::MAX as u128;
    let (a1, a0) = (a >> 64, a & mask);
    let (b1, b0) = (b >> 64, b & mask);
    let (mid, mid_carry) = (a1 * b0).overflowing_add(a0 * b1);
    let (lo, lo_carry) = (a0 * b0).overflowing_add(mid << 64);
    let hi = a1 * b1 + (mid >> 64) + ((mid_carry as u128) << 64) + lo_carry as u128;
    if hi == 0 {
        return (lo / d, lo % d);
    }
    if hi >= d {
        return (u128::MAX, 0);
    }
    // Long division of (hi, lo) by d. The running remainder stays below 2d, so a carry
    // bit plus a wrapping subtraction keeps it exact.
    let mut remainder = hi;
    let mut quotient = 0u128;
    for bit in (0..128).rev() {
        let carry = remainder >> 127;
        remainder = (remainder << 1) | ((lo >> bit) & 1);
        if carry == 1 || remainder >= d {
            remainder = remainder.wrapping_sub(d);
            quotient |= 1 << bit;
        }
    }
    (quotient, remainder)
}

/// The Pipeline market PDA for a pool of this program.
fn pipeline_market_signer(pool: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[pipeline_seeds::MARKET, crate::ID.as_ref(), pool.as_ref()],
        &Pubkey::new_from_array(psi::PIPELINE_PROGRAM_ID),
    )
    .0
}

fn borsh_encode<T: AnchorSerialize>(value: &T) -> Result<Vec<u8>> {
    let mut encoded = Vec::new();
    value.serialize(&mut encoded)?;
    Ok(encoded)
}

fn token_balance(account: &AccountInfo) -> Result<u64> {
    let data = account.try_borrow_data()?;
    require!(data.len() >= 72, FlywheelError::WrongAccount);
    Ok(u64::from_le_bytes(data[64..72].try_into().unwrap()))
}

/// `transfer_checked` that forwards transfer-hook accounts to the token program.
#[allow(clippy::too_many_arguments)]
fn transfer_checked<'info>(
    token_program: &AccountInfo<'info>,
    from: &AccountInfo<'info>,
    mint: &AccountInfo<'info>,
    to: &AccountInfo<'info>,
    authority: &AccountInfo<'info>,
    hook_accounts: &[AccountInfo<'info>],
    amount: u64,
    decimals: u8,
    signer_seeds: &[&[&[u8]]],
) -> Result<()> {
    let mut data = vec![12u8];
    data.extend_from_slice(&amount.to_le_bytes());
    data.push(decimals);
    let mut metas = vec![
        AccountMeta::new(from.key(), false),
        AccountMeta::new_readonly(mint.key(), false),
        AccountMeta::new(to.key(), false),
        AccountMeta::new_readonly(authority.key(), true),
    ];
    let mut infos = vec![from.clone(), mint.clone(), to.clone(), authority.clone()];
    for account in hook_accounts {
        metas.push(if account.is_writable {
            AccountMeta::new(account.key(), false)
        } else {
            AccountMeta::new_readonly(account.key(), false)
        });
        infos.push(account.clone());
    }
    infos.push(token_program.clone());
    invoke_signed(
        &Instruction {
            program_id: token_program.key(),
            accounts: metas,
            data,
        },
        &infos,
        signer_seeds,
    )?;
    Ok(())
}

/// The parameter hash at the start of the init data, used as a seed.
fn params_seed(data: &[u8]) -> &[u8] {
    data.get(..32).unwrap_or(&[0; 32])
}

#[event]
pub struct Trade {
    pub pool: Pubkey,
    pub buy: bool,
    pub amount_in: u64,
    pub amount_out: u64,
    pub fee_bps: u16,
    pub fee: u64,
}

/// Accounts passed by the router to `pipeline_init_market`: the four fixed accounts,
/// then this strategy's own.
#[derive(Accounts)]
#[instruction(data: Vec<u8>)]
pub struct InitMarket<'info> {
    pub market_signer: Signer<'info>,
    #[account(
        init,
        payer = payer,
        space = 8 + Pool::INIT_SPACE,
        seeds = [b"pool", quote_mint.key().as_ref(), token_mint.key().as_ref(), params_seed(&data)],
        bump,
    )]
    pub pool: Account<'info, Pool>,
    /// The router's setup payer, funded by the market creator.
    #[account(mut)]
    pub payer: Signer<'info>,
    pub system_program: Program<'info, System>,
    pub quote_mint: InterfaceAccount<'info, Mint>,
    pub token_mint: InterfaceAccount<'info, Mint>,
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = quote_mint,
        associated_token::authority = pool,
        associated_token::token_program = quote_token_program,
    )]
    pub quote_vault: InterfaceAccount<'info, TokenAccount>,
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = token_mint,
        associated_token::authority = pool,
        associated_token::token_program = token_token_program,
    )]
    pub token_vault: InterfaceAccount<'info, TokenAccount>,
    pub quote_token_program: Interface<'info, TokenInterface>,
    pub token_token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
}

#[derive(Accounts)]
pub struct MarketInfoAccounts<'info> {
    pub pool: Account<'info, Pool>,
}

/// The fixed trade accounts, read-only, for quotes and account resolution.
#[derive(Accounts)]
pub struct ReadTrade<'info> {
    /// CHECK: unused in reads.
    pub market_signer: UncheckedAccount<'info>,
    pub pool: Account<'info, Pool>,
    /// CHECK: unused in reads.
    pub trader: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub trader_input: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub trader_output: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub input_vault: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub input_mint: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub output_mint: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub input_token_program: UncheckedAccount<'info>,
    /// CHECK: unused in reads.
    pub output_token_program: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct SwapAccounts<'info> {
    pub market_signer: Signer<'info>,
    #[account(mut)]
    pub pool: Account<'info, Pool>,
    /// CHECK: identity only; never a signer here.
    pub trader: UncheckedAccount<'info>,
    /// CHECK: the token program checks it.
    #[account(mut)]
    pub trader_input: UncheckedAccount<'info>,
    /// CHECK: receives output; the token program checks it.
    #[account(mut)]
    pub trader_output: UncheckedAccount<'info>,
    /// CHECK: compared with the pool's vault for the input mint.
    #[account(mut)]
    pub input_vault: UncheckedAccount<'info>,
    pub input_mint: InterfaceAccount<'info, Mint>,
    pub output_mint: InterfaceAccount<'info, Mint>,
    pub input_token_program: Interface<'info, TokenInterface>,
    pub output_token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct AddLiquidity<'info> {
    pub creator: Signer<'info>,
    #[account(
        mut,
        has_one = creator,
        has_one = quote_mint,
        has_one = token_mint,
        has_one = quote_vault,
        has_one = token_vault,
    )]
    pub pool: Account<'info, Pool>,
    /// CHECK: the token program checks the source and the creator's authority.
    #[account(mut)]
    pub creator_quote: UncheckedAccount<'info>,
    /// CHECK: the token program checks the source and the creator's authority.
    #[account(mut)]
    pub creator_token: UncheckedAccount<'info>,
    /// CHECK: matched against the pool.
    #[account(mut)]
    pub quote_vault: UncheckedAccount<'info>,
    /// CHECK: matched against the pool.
    #[account(mut)]
    pub token_vault: UncheckedAccount<'info>,
    pub quote_mint: InterfaceAccount<'info, Mint>,
    pub token_mint: InterfaceAccount<'info, Mint>,
    pub quote_token_program: Interface<'info, TokenInterface>,
    pub token_token_program: Interface<'info, TokenInterface>,
}

#[error_code]
pub enum FlywheelError {
    #[msg("Init data is not hash ‖ InitParams, or the parameters are invalid")]
    BadInitData,
    #[msg("A fee is above the 10% cap")]
    FeeTooHigh,
    #[msg("Caller is not this pool's Pipeline market")]
    NotPipeline,
    #[msg("Unexpected account")]
    WrongAccount,
    #[msg("This pool only trades exact-in")]
    ExactOutUnsupported,
    #[msg("Pool has no liquidity")]
    InsufficientLiquidity,
    #[msg("The pool is already funded")]
    AlreadyFunded,
    #[msg("Liquidity must add both sides")]
    OneSidedDeposit,
    #[msg("Arithmetic overflow")]
    MathOverflow,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_never_empties_the_pool() {
        assert_eq!(out_given_in(1_000, 1_000, 0), 0);
        assert_eq!(out_given_in(1_000, 1_000, 1_000), 500);
        assert!(out_given_in(1, u64::MAX, u64::MAX) < u64::MAX);
    }
}
