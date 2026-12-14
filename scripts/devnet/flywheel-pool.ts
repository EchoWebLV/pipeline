// Lists flywheel-pool on Pipeline's router and trades a demo pool through it:
//
//   1. check the program is deployed and the wallet is its upgrade authority;
//   2. check the published metadata;
//   3. register the strategy (0.01 devnet SOL, once) or point it at new metadata;
//   4. wrap devnet SOL to pay with, and create a test token with a name, a symbol and an
//      image (Metaplex metadata) whose mint authority is then revoked, so its supply can
//      only fall by burning;
//   5. create the pool through the router and fund it with the program's add_liquidity;
//   6. trade through the router: a buy that burns inside the swap, a sell that sets its
//      burn aside, a buy that burns both, a large buy that lifts the price, then (once the
//      average price has caught up) a buy and a sell at lower fees;
//   7. burn what the last sell set aside with burn_pending, which takes no signer;
//   8. unwrap the SOL that is left, if this run made the wallet's wrapped-SOL account.
//
// Every trade is checked against its own Trade event and its quote, and every change in
// the token's supply against the pool's burn record.
//
// Usage, after `npm ci && npm run build` in sdk/ts and `npm ci` here:
//   METADATA_URI=https://…/metadata.json node flywheel-pool.ts
// Environment:
//   METADATA_URI  where programs/flywheel-pool/metadata.json is published
//   KEYPAIR       pays and signs; it must be the program's upgrade authority to register
//                 (default ~/.config/solana/id.json)
//   PROGRAM_ID    default: the address in declare_id!
//   RPC_URL       default https://api.devnet.solana.com
//   TOKEN_URI     the test token's metadata JSON (default: the demo token's). Use a host that
//                 answers fast: terminals that copy the image give the download a few seconds

import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';

import {
    AccountRole,
    address,
    addSignersToTransactionMessage,
    appendTransactionMessageInstructions,
    createDefaultRpcTransport,
    createKeyPairSignerFromBytes,
    createSolanaRpcFromTransport,
    createTransactionMessage,
    generateKeyPairSigner,
    getAddressEncoder,
    getBase64EncodedWireTransaction,
    getProgramDerivedAddress,
    getSignatureFromTransaction,
    getU16Encoder,
    getU32Encoder,
    getU64Encoder,
    pipe,
    setTransactionMessageFeePayerSigner,
    setTransactionMessageLifetimeUsingBlockhash,
    signTransactionMessageWithSigners,
    type AccountMeta,
    type Address,
    type Instruction,
    type KeyPairSigner,
    type Signature,
} from '@solana/kit';
import { getCreateAccountInstruction, getTransferSolInstruction, SYSTEM_PROGRAM_ADDRESS } from '@solana-program/system';
import {
    AuthorityType,
    getCloseAccountInstruction,
    getCreateAssociatedTokenIdempotentInstructionAsync,
    getInitializeMint2Instruction,
    getMintSize,
    getMintToInstruction,
    getSetAuthorityInstruction,
    getSyncNativeInstruction,
    TOKEN_PROGRAM_ADDRESS,
} from '@solana-program/token';
import * as pipeline from '@pipeline-sol/sdk';

const DEFAULT_PROGRAM_ID = '9wwTpv5D29J4UJ3a8bgfkcTCZpcrqYiuueXnBZ5ZftFF';
const TOKEN = TOKEN_PROGRAM_ADDRESS;
const COMPUTE_BUDGET = address('ComputeBudget111111111111111111111111111111');
const TOKEN_METADATA = address('metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s');

// The pool is paired with SOL (wrapped SOL, 9 decimals), so wallets and explorers can show
// prices and market cap in SOL. The token has 6 decimals and a supply of 1B.
const SOL = pipeline.NATIVE_MINT_ADDRESS;
const SOL_UNIT = 1_000_000_000n;
const TOKEN_UNIT = 1_000_000n;
const SUPPLY = 1_000_000_000n * TOKEN_UNIT;
// 0.05 SOL against 800M tokens: a price of 6.25e-11 SOL and a market cap of 0.0625 SOL.
// The amounts are small because the devnet faucet gives little SOL.
const SOL_LIQUIDITY = SOL_UNIT / 20n;
const TOKEN_LIQUIDITY = 800_000_000n * TOKEN_UNIT;

// The test token's name, symbol and metadata JSON (which links its image). Both files are
// served from a commit of a gist, so the links can't change and answer in well under a second.
const TOKEN_NAME = 'Flywheel Demo';
const TOKEN_SYMBOL = 'FLY';
const TOKEN_URI =
    process.env.TOKEN_URI ??
    'https://gist.githubusercontent.com/EchoWebLV/b8424110c2c993e3ccc35250826b483e/raw/404e177da9cec9636a5f9a1b5ef52daf0900d54d/flywheel-demo-token.json';

// The demo pool: buys pay 5% falling to 1% and sells 5% falling to 2% as market cap goes
// from 0.0625 to 0.625 SOL; half of every fee buys back and burns. The average price closes
// the gap to a new price in 10 slots, short so the demo can show the fee move.
const PARAMS = {
    buyFee: { start: 500, end: 100 },
    sellFee: { start: 500, end: 200 },
    mcapStart: SOL_UNIT / 16n,
    mcapEnd: (SOL_UNIT * 10n) / 16n,
    emaWindowSlots: 10n,
    burnShareBps: 5_000,
};

const SMALL_BUY = SOL_UNIT / 1_000n;
const LARGE_BUY = SOL_UNIT / 20n;
const SELL = 10_000_000n * TOKEN_UNIT;
// What the run pays in: the pool's SOL side and its four buys.
const SOL_NEEDED = SOL_LIQUIDITY + 3n * SMALL_BUY + LARGE_BUY;
// The fee follows the average price, which keeps moving toward the pool price for a few
// slots after a trade even when nobody else trades. A quote is for the slot it was
// simulated in, so the swap leaves 1% of room.
const SLIPPAGE_BPS = 100n;
// The most SOL the pool's setup may spend on rent; the router returns the rest.
const MAX_CREATOR_LAMPORTS = 20_000_000n;

// Byte offsets in the Pool account (see `pool_state` in crates/pipeline-tests/tests/flywheel.rs).
const POOL = { quoteReserve: 232, tokenReserve: 240, pendingBurn: 306, totalBurned: 314 };

const rpcUrl = process.env.RPC_URL ?? 'https://api.devnet.solana.com';
const onDevnet = rpcUrl.includes('devnet');

// Public RPC endpoints rate-limit bursts (HTTP 429); retry those with back-off.
const baseTransport = createDefaultRpcTransport({ url: rpcUrl });
const retryingTransport = (async (...args: Parameters<typeof baseTransport>) => {
    for (let attempt = 0; ; attempt++) {
        try {
            return await baseTransport(...args);
        } catch (error) {
            if (attempt >= 8 || !String(error).includes('429')) throw error;
            await new Promise((resolve) => setTimeout(resolve, 500 * 2 ** attempt));
        }
    }
}) as typeof baseTransport;
const rpc = createSolanaRpcFromTransport(retryingTransport);

function step(title: string) {
    console.log(`\n== ${title}`);
}

function info(message: string) {
    console.log(`   ${message}`);
}

function fail(message: string): never {
    console.error(`\nStopped: ${message}`);
    process.exit(1);
}

function explorer(kind: 'tx' | 'address', value: string) {
    return `https://explorer.solana.com/${kind}/${value}${onDevnet ? '?cluster=devnet' : ''}`;
}

function sha256(...parts: Uint8Array[]): Uint8Array {
    const hash = createHash('sha256');
    for (const part of parts) hash.update(part);
    return new Uint8Array(hash.digest());
}

function concat(...parts: (Uint8Array | ArrayLike<number>)[]): Uint8Array {
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let offset = 0;
    for (const part of parts) {
        out.set(part, offset);
        offset += part.length;
    }
    return out;
}

const u16 = (value: number) => getU16Encoder().encode(value);
const u32 = (value: number) => getU32Encoder().encode(value);
const u64 = (value: bigint) => getU64Encoder().encode(value);
const key = (value: Address) => getAddressEncoder().encode(value);

/** `sha256(params) ‖ params`, with `params` the Borsh encoding of the program's `InitParams`. */
function initData(creator: Address): Uint8Array {
    const params = concat(
        key(creator),
        u16(PARAMS.buyFee.start),
        u16(PARAMS.buyFee.end),
        u16(PARAMS.sellFee.start),
        u16(PARAMS.sellFee.end),
        u64(PARAMS.mcapStart),
        u64(PARAMS.mcapEnd),
        u64(PARAMS.emaWindowSlots),
        u16(PARAMS.burnShareBps),
    );
    return concat(sha256(params), params);
}

function anchorDiscriminator(preimage: string): Uint8Array {
    return sha256(new TextEncoder().encode(preimage)).slice(0, 8);
}

function setComputeUnitLimit(units: number): Instruction {
    const data = new Uint8Array(5);
    data[0] = 2;
    new DataView(data.buffer).setUint32(1, units, true);
    return { programAddress: COMPUTE_BUDGET, accounts: [], data };
}

async function loadWallet(): Promise<KeyPairSigner> {
    const path = process.env.KEYPAIR ?? join(homedir(), '.config/solana/id.json');
    return createKeyPairSignerFromBytes(new Uint8Array(JSON.parse(readFileSync(path, 'utf8'))));
}

/** Sends a transaction and waits for confirmation by polling (public RPCs often refuse WebSockets). */
async function send(
    label: string,
    payer: KeyPairSigner,
    instructions: Instruction[],
    extra: KeyPairSigner[] = [],
): Promise<Signature> {
    const { value: blockhash } = await rpc.getLatestBlockhash({ commitment: 'confirmed' }).send();
    const message = pipe(
        createTransactionMessage({ version: 0 }),
        (m) => setTransactionMessageFeePayerSigner(payer, m),
        (m) => setTransactionMessageLifetimeUsingBlockhash(blockhash, m),
        (m) => appendTransactionMessageInstructions(instructions, m),
        (m) => addSignersToTransactionMessage(extra, m),
    );
    const signed = await signTransactionMessageWithSigners(message);
    const signature = getSignatureFromTransaction(signed);
    await rpc.sendTransaction(getBase64EncodedWireTransaction(signed), { encoding: 'base64' }).send();
    for (let i = 0; ; i++) {
        const { value } = await rpc.getSignatureStatuses([signature]).send();
        const status = value[0];
        if (status?.err) {
            const err = JSON.stringify(status.err, (_, v) => (typeof v === 'bigint' ? Number(v) : v));
            fail(`${label} failed: ${err} (${explorer('tx', signature)})`);
        }
        if (status?.confirmationStatus === 'confirmed' || status?.confirmationStatus === 'finalized') break;
        if (i > 120) fail(`${label}: not confirmed after 60 s (${explorer('tx', signature)})`);
        await new Promise((resolve) => setTimeout(resolve, 500));
    }
    info(`${label}: ${explorer('tx', signature)}`);
    return signature;
}

async function accountData(account: Address): Promise<Uint8Array | null> {
    const { value } = await rpc.getAccountInfo(account, { encoding: 'base64', commitment: 'confirmed' }).send();
    return value ? new Uint8Array(Buffer.from(value.data[0], 'base64')) : null;
}

async function tokenBalance(account: Address): Promise<bigint> {
    const { value } = await rpc.getTokenAccountBalance(account, { commitment: 'confirmed' }).send();
    return BigInt(value.amount);
}

async function supplyOf(mint: Address): Promise<bigint> {
    const { value } = await rpc.getTokenSupply(mint, { commitment: 'confirmed' }).send();
    return BigInt(value.amount);
}

type PoolState = { quoteReserve: bigint; tokenReserve: bigint; pendingBurn: bigint; totalBurned: bigint };

async function poolState(pool: Address): Promise<PoolState> {
    const data = (await accountData(pool)) ?? fail(`no pool at ${pool}`);
    const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
    const at = (offset: number) => view.getBigUint64(offset, true);
    return {
        quoteReserve: at(POOL.quoteReserve),
        tokenReserve: at(POOL.tokenReserve),
        pendingBurn: at(POOL.pendingBurn),
        totalBurned: at(POOL.totalBurned),
    };
}

type TradeEvent = {
    buy: boolean;
    amountIn: bigint;
    amountOut: bigint;
    feeBps: number;
    fee: bigint;
    marketCap: bigint;
    setAside: bigint;
};
type BurnedEvent = { amount: bigint; totalBurned: bigint };

const TRADE_EVENT = anchorDiscriminator('event:Trade');
const BURNED_EVENT = anchorDiscriminator('event:Burned');

/** The program's `Trade` and `Burned` events, read from the transaction's logs. */
async function events(signature: Signature): Promise<{ trades: TradeEvent[]; burns: BurnedEvent[] }> {
    for (let i = 0; i < 20; i++) {
        const tx = await rpc
            .getTransaction(signature, { commitment: 'confirmed', maxSupportedTransactionVersion: 0, encoding: 'json' })
            .send();
        if (tx?.meta?.logMessages) {
            const trades: TradeEvent[] = [];
            const burns: BurnedEvent[] = [];
            for (const line of tx.meta.logMessages) {
                if (!line.startsWith('Program data: ')) continue;
                const bytes = new Uint8Array(Buffer.from(line.slice('Program data: '.length), 'base64'));
                const head = bytes.slice(0, 8);
                const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
                const same = (d: Uint8Array) => d.every((b, j) => head[j] === b);
                if (same(TRADE_EVENT) && bytes.length >= 8 + 83) {
                    // pool (32), buy (1), amount_in, amount_out, fee_bps (2), fee, market_cap (16), set_aside
                    const o = 8 + 32;
                    trades.push({
                        buy: bytes[o] === 1,
                        amountIn: view.getBigUint64(o + 1, true),
                        amountOut: view.getBigUint64(o + 9, true),
                        feeBps: view.getUint16(o + 17, true),
                        fee: view.getBigUint64(o + 19, true),
                        marketCap: view.getBigUint64(o + 27, true) + (view.getBigUint64(o + 35, true) << 64n),
                        setAside: view.getBigUint64(o + 43, true),
                    });
                } else if (same(BURNED_EVENT) && bytes.length >= 8 + 48) {
                    burns.push({
                        amount: view.getBigUint64(8 + 32, true),
                        totalBurned: view.getBigUint64(8 + 40, true),
                    });
                }
            }
            return { trades, burns };
        }
        await new Promise((resolve) => setTimeout(resolve, 500));
    }
    fail(`could not read the logs of ${signature}`);
}

/** Borsh string: a u32 length, then the UTF-8 bytes. */
function borshString(value: string): Uint8Array {
    const bytes = new TextEncoder().encode(value);
    return concat(u32(bytes.length), bytes);
}

/**
 * Metaplex Token Metadata's CreateMetadataAccountV3: gives the mint a name, a symbol and a
 * link to its metadata JSON. The mint authority signs, so this runs before it is revoked.
 * The metadata is created immutable: nobody can change the name or the image afterwards.
 */
async function createMetadataInstruction(wallet: KeyPairSigner, mint: Address): Promise<Instruction> {
    const [metadata] = await getProgramDerivedAddress({
        programAddress: TOKEN_METADATA,
        seeds: ['metadata', key(TOKEN_METADATA), key(mint)],
    });
    return {
        programAddress: TOKEN_METADATA,
        accounts: [
            { address: metadata, role: AccountRole.WRITABLE },
            { address: mint, role: AccountRole.READONLY },
            { address: wallet.address, role: AccountRole.READONLY_SIGNER }, // mint authority
            { address: wallet.address, role: AccountRole.WRITABLE_SIGNER }, // payer
            { address: wallet.address, role: AccountRole.READONLY }, // update authority
            { address: SYSTEM_PROGRAM_ADDRESS, role: AccountRole.READONLY },
        ],
        data: concat(
            [33], // CreateMetadataAccountV3
            borshString(TOKEN_NAME),
            borshString(TOKEN_SYMBOL),
            borshString(TOKEN_URI),
            u16(0), // seller fee
            [0, 0, 0], // no creators, collection or uses
            [0], // not mutable
            [0], // no collection details
        ),
    };
}

/**
 * A new SPL Token mint with metadata and the whole supply minted to the wallet. Its mint
 * authority is then revoked, so the supply can only fall.
 */
async function createTestToken(wallet: KeyPairSigner) {
    const mint = await generateKeyPairSigner();
    const space = BigInt(getMintSize());
    const rent = await rpc.getMinimumBalanceForRentExemption(space).send();
    const holder = await pipeline.associatedTokenAddress(wallet.address, mint.address, TOKEN);
    await send(
        'create token',
        wallet,
        [
            getCreateAccountInstruction({
                payer: wallet,
                newAccount: mint,
                lamports: rent,
                space,
                programAddress: TOKEN,
            }),
            getInitializeMint2Instruction({ mint: mint.address, decimals: 6, mintAuthority: wallet.address }),
            await createMetadataInstruction(wallet, mint.address),
            await getCreateAssociatedTokenIdempotentInstructionAsync({
                payer: wallet,
                owner: wallet.address,
                mint: mint.address,
            }),
            getMintToInstruction({ mint: mint.address, token: holder, mintAuthority: wallet, amount: SUPPLY }),
            getSetAuthorityInstruction({
                owned: mint.address,
                owner: wallet,
                authorityType: AuthorityType.MintTokens,
                newAuthority: null,
            }),
        ],
        [mint],
    );
    info(`token: ${mint.address}, "${TOKEN_NAME}" (${TOKEN_SYMBOL}), mint authority revoked`);
    info(`metadata: ${TOKEN_URI}`);
    return mint.address;
}

/**
 * Wraps `amount` SOL into the wallet's wrapped-SOL account, creating the account if needed.
 * Returns whether this call created it.
 */
async function wrapSol(wallet: KeyPairSigner, amount: bigint): Promise<boolean> {
    const account = await pipeline.associatedTokenAddress(wallet.address, SOL, TOKEN);
    const created = (await accountData(account)) === null;
    await send(`wrap ${formatUnits(amount, SOL_UNIT)} SOL`, wallet, [
        await getCreateAssociatedTokenIdempotentInstructionAsync({ payer: wallet, owner: wallet.address, mint: SOL }),
        getTransferSolInstruction({ source: wallet, destination: account, amount }),
        getSyncNativeInstruction({ account }),
    ]);
    return created;
}

function formatUnits(amount: bigint, unit: bigint): string {
    const whole = amount / unit;
    const fraction = (amount % unit)
        .toString()
        .padStart(unit.toString().length - 1, '0')
        .replace(/0+$/, '');
    return fraction ? `${whole}.${fraction}` : `${whole}`;
}

async function main() {
    const metadataUri = process.env.METADATA_URI ?? fail('set METADATA_URI to where metadata.json is published');
    const wallet = await loadWallet();
    const programId = address(process.env.PROGRAM_ID ?? DEFAULT_PROGRAM_ID);
    console.log(`Pipeline router ${pipeline.PIPELINE_PROGRAM_ADDRESS} on ${onDevnet ? 'devnet' : 'a custom cluster'}`);
    console.log(`Strategy ${programId}, wallet ${wallet.address}`);

    step('1. Checking the program');
    const program = await pipeline.inspectProgram(rpc, programId, { hashExecutable: false });
    if (!program.deployed) fail(`nothing is deployed at ${programId}`);
    if (program.upgradeAuthority !== wallet.address) {
        fail(
            `registration must be signed by the upgrade authority (${program.upgradeAuthority ?? 'none'}), not ${wallet.address}`,
        );
    }
    info(`deployed (${program.loader} loader), upgrade authority ${program.upgradeAuthority}`);

    step('2. Checking metadata');
    const published = await pipeline.fetchStrategyMetadata(metadataUri);
    if (!published.ok) fail(`${metadataUri} can't be used: ${published.reason}: ${published.errors.join('; ')}`);
    info(`${metadataUri} is valid: "${published.value.name}"`);

    step('3. Registering the strategy');
    const config = pipeline.decodeConfig((await accountData(await pipeline.configPda())) ?? new Uint8Array());
    if (!config) fail('the Pipeline router has no config on this cluster');
    const strategyData = await accountData(await pipeline.strategyPda(programId));
    if (!strategyData) {
        info(`registering, which costs the listing fee: ${Number(config.listingFeeLamports) / 1e9} SOL`);
        await send('register_strategy', wallet, [
            await pipeline.registerStrategy({
                payer: wallet.address,
                registrar: wallet.address,
                strategyProgram: programId,
                listingFeeRecipient: config.listingFeeRecipient,
                metadataUri,
                maxListingFeeLamports: config.listingFeeLamports,
            }),
        ]);
    } else if (pipeline.decodeStrategy(strategyData)?.metadataUri !== metadataUri) {
        info('already registered; pointing it at the new metadata URI');
        await send('update_metadata', wallet, [
            await pipeline.updateMetadata({ registrar: wallet.address, strategyProgram: programId, metadataUri }),
        ]);
    } else {
        info('already registered with this metadata URI');
    }

    step('4. Wrapping SOL and creating a test token');
    const quoteMint = SOL;
    const madeSolAccount = await wrapSol(wallet, SOL_NEEDED);
    const tokenMint = await createTestToken(wallet);

    step('5. Creating the pool through the router and funding it');
    const data = initData(wallet.address);
    const [pool] = await getProgramDerivedAddress({
        programAddress: programId,
        seeds: ['pool', key(quoteMint), key(tokenMint), data.slice(0, 32)],
    });
    const quoteVault = await pipeline.associatedTokenAddress(pool, quoteMint, TOKEN);
    const tokenVault = await pipeline.associatedTokenAddress(pool, tokenMint, TOKEN);
    const strategyAccounts: AccountMeta[] = [
        { address: quoteMint, role: AccountRole.READONLY },
        { address: tokenMint, role: AccountRole.READONLY },
        { address: quoteVault, role: AccountRole.WRITABLE },
        { address: tokenVault, role: AccountRole.WRITABLE },
        { address: TOKEN, role: AccountRole.READONLY },
        { address: TOKEN, role: AccountRole.READONLY },
        { address: pipeline.ASSOCIATED_TOKEN_PROGRAM_ADDRESS, role: AccountRole.READONLY },
    ];
    const listing = await pipeline.createAndListMarketInstructions({
        creator: wallet.address,
        strategyProgram: programId,
        marketState: pool,
        marketStateSigns: false,
        initData: data,
        maxCreatorLamports: MAX_CREATOR_LAMPORTS,
        strategyAccounts,
        mints: [
            { mint: quoteMint, tokenProgram: TOKEN },
            { mint: tokenMint, tokenProgram: TOKEN },
        ],
    });
    const walletQuote = await pipeline.associatedTokenAddress(wallet.address, quoteMint, TOKEN);
    const walletToken = await pipeline.associatedTokenAddress(wallet.address, tokenMint, TOKEN);
    const addLiquidity: Instruction = {
        programAddress: programId,
        accounts: [
            { address: wallet.address, role: AccountRole.READONLY_SIGNER },
            { address: pool, role: AccountRole.WRITABLE },
            { address: walletQuote, role: AccountRole.WRITABLE },
            { address: walletToken, role: AccountRole.WRITABLE },
            { address: quoteVault, role: AccountRole.WRITABLE },
            { address: tokenVault, role: AccountRole.WRITABLE },
            { address: quoteMint, role: AccountRole.READONLY },
            { address: tokenMint, role: AccountRole.READONLY },
            { address: TOKEN, role: AccountRole.READONLY },
            { address: TOKEN, role: AccountRole.READONLY },
        ],
        data: concat(anchorDiscriminator('global:add_liquidity'), u64(SOL_LIQUIDITY), u64(TOKEN_LIQUIDITY)),
    };
    // The guide's advice: fund the pool in the transaction that creates it.
    await send('create_market + init_fee_account x2 + add_liquidity', wallet, [...listing, addLiquidity]);
    const marketAddress = await pipeline.marketPda(programId, pool);
    const market = pipeline.decodeMarket((await accountData(marketAddress)) ?? new Uint8Array());
    if (!market) fail(`the router has no market at ${marketAddress}`);
    const view = pipeline.marketViewFromMarket(marketAddress, market, [TOKEN, TOKEN]);
    if (view.mints[0] !== quoteMint || view.mints[1] !== tokenMint || view.feeMint !== quoteMint) {
        fail('the market should record SOL first, the token second, and SOL as its fee mint');
    }
    info(`market ${marketAddress} (${explorer('address', marketAddress)})`);
    info(`pool   ${pool}`);
    info(
        `funded with ${formatUnits(SOL_LIQUIDITY, SOL_UNIT)} SOL and ${formatUnits(TOKEN_LIQUIDITY, TOKEN_UNIT)} tokens`,
    );

    const simulation = { commitment: 'confirmed' } as const;

    async function trade(label: string, buy: boolean, amountIn: bigint) {
        const [inputIndex, outputIndex] = buy ? [0, 1] : [1, 0];
        const inputMint = view.mints[inputIndex]!;
        const outputMint = view.mints[outputIndex]!;
        const request = {
            mode: pipeline.TradeMode.ExactIn,
            inputIndex,
            outputIndex,
            amount: amountIn,
            trader: wallet.address,
            extra: new Uint8Array(),
        };
        const accounts = await pipeline.resolveAccounts(rpc, view, request, wallet.address, simulation);
        const passesMint = accounts.some((a) => a.address === tokenMint && a.role === AccountRole.WRITABLE);
        if (buy !== passesMint) fail(`${label}: a buy should pass the token mint writable, a sell should not`);
        const { quote } = await pipeline.quoteStrategy(rpc, view, request, accounts, wallet.address, simulation);
        const feeSide = pipeline.feeSideOf(market!, outputMint);
        const kept = feeSide === 'output' ? pipeline.keptAfterOutputFee(quote.amountOut) : quote.amountOut;
        const minAmountOut = kept - (kept * SLIPPAGE_BPS) / 10_000n;
        const traderOutput = buy ? walletToken : walletQuote;
        const [before, supplyBefore, poolBefore] = await Promise.all([
            tokenBalance(traderOutput),
            supplyOf(tokenMint),
            poolState(pool),
        ]);
        const signature = await send(label, wallet, [
            setComputeUnitLimit(400_000),
            await pipeline.swap(
                {
                    trader: wallet.address,
                    strategyProgram: programId,
                    marketState: pool,
                    traderInput: buy ? walletQuote : walletToken,
                    traderOutput,
                    inputVault: view.vaults[inputIndex]!,
                    inputMint,
                    outputMint,
                    inputTokenProgram: TOKEN,
                    outputTokenProgram: TOKEN,
                    strategyAccounts: accounts,
                },
                {
                    mode: pipeline.TradeMode.ExactIn,
                    amountIn,
                    amountOut: 0n,
                    minAmountOut,
                    integratorFeeBps: 0,
                    extra: new Uint8Array(),
                },
                feeSide,
            ),
        ]);
        const [after, supplyAfter, poolAfter, logged] = await Promise.all([
            tokenBalance(traderOutput),
            supplyOf(tokenMint),
            poolState(pool),
            events(signature),
        ]);
        // The swap's own Trade event is exact; the quote was for an earlier slot.
        const received = after - before;
        const event = logged.trades[0] ?? fail(`${label}: no Trade event`);
        const reported = feeSide === 'output' ? pipeline.keptAfterOutputFee(event.amountOut) : event.amountOut;
        if (received !== reported) fail(`${label}: received ${received}, the Trade event says ${reported}`);
        if (received < minAmountOut) fail(`${label}: received ${received}, below the minimum ${minAmountOut}`);
        const burned = supplyBefore - supplyAfter;
        if (burned !== poolAfter.totalBurned - poolBefore.totalBurned) {
            fail(
                `${label}: supply fell by ${burned} but the pool recorded ${poolAfter.totalBurned - poolBefore.totalBurned}`,
            );
        }
        const [inUnit, outUnit] = buy ? [SOL_UNIT, TOKEN_UNIT] : [TOKEN_UNIT, SOL_UNIT];
        const quoted = received === kept ? 'as quoted' : `quoted ${formatUnits(kept, outUnit)}`;
        info(
            `${formatUnits(amountIn, inUnit)} in, ${formatUnits(received, outUnit)} out (${quoted}), ` +
                `fee ${event.feeBps / 100}% at a market cap of ${formatUnits(event.marketCap, SOL_UNIT)} SOL`,
        );
        info(
            `burned ${formatUnits(burned, TOKEN_UNIT)} tokens in this swap, ` +
                `set aside ${formatUnits(poolAfter.pendingBurn, TOKEN_UNIT)}, supply now ${formatUnits(supplyAfter, TOKEN_UNIT)}`,
        );
    }

    step('6. Trading through the router');
    await trade('buy', true, SMALL_BUY);
    await trade('sell', false, SELL);
    await trade('buy (burns what the sell set aside)', true, SMALL_BUY);
    await trade('large buy', true, LARGE_BUY);
    const lifted = await rpc.getSlot({ commitment: 'confirmed' }).send();
    info(`waiting ${PARAMS.emaWindowSlots + 2n} slots for the average price to catch up`);
    while ((await rpc.getSlot({ commitment: 'confirmed' }).send()) < lifted + PARAMS.emaWindowSlots + 2n) {
        await new Promise((resolve) => setTimeout(resolve, 400));
    }
    await trade('buy at the higher market cap', true, SMALL_BUY);
    await trade('sell at the higher market cap', false, SELL);

    step('7. Burning what the last sell set aside, with burn_pending');
    const pending = (await poolState(pool)).pendingBurn;
    const supplyBefore = await supplyOf(tokenMint);
    const signature = await send('burn_pending', wallet, [
        {
            programAddress: programId,
            accounts: [
                { address: pool, role: AccountRole.WRITABLE },
                { address: tokenVault, role: AccountRole.WRITABLE },
                { address: tokenMint, role: AccountRole.WRITABLE },
                { address: TOKEN, role: AccountRole.READONLY },
            ],
            data: anchorDiscriminator('global:burn_pending'),
        },
    ]);
    const supplyAfter = await supplyOf(tokenMint);
    const { burns } = await events(signature);
    if (supplyBefore - supplyAfter !== pending || burns[0]?.amount !== pending) {
        fail(`burn_pending burned ${supplyBefore - supplyAfter}, expected ${pending}`);
    }
    const final = await poolState(pool);
    info(`burned ${formatUnits(pending, TOKEN_UNIT)} tokens; nothing is pending now (${final.pendingBurn})`);

    step('8. Unwrapping the SOL that is left');
    const left = await tokenBalance(walletQuote);
    if (madeSolAccount) {
        await send('close the wrapped-SOL account', wallet, [
            getCloseAccountInstruction({ account: walletQuote, destination: wallet.address, owner: wallet }),
        ]);
        info(`${formatUnits(left, SOL_UNIT)} SOL is back in the wallet`);
    } else {
        info(
            `the wallet already had a wrapped-SOL account, so it is left open with ${formatUnits(left, SOL_UNIT)} SOL`,
        );
    }

    step('Done');
    info(`token supply: ${formatUnits(SUPPLY, TOKEN_UNIT)} at the start, ${formatUnits(supplyAfter, TOKEN_UNIT)} now`);
    info(`burned in all: ${formatUnits(final.totalBurned, TOKEN_UNIT)} tokens, matching the pool's record`);
    info(`program ${explorer('address', programId)}`);
    info(`market  ${explorer('address', marketAddress)}`);
    info(`token   ${explorer('address', tokenMint)}`);
}

main().catch((error) => {
    console.error(error);
    process.exit(1);
});
