//! Tidepool pool: a constant-product AMM (x * y = k) for two tokens.
//!
//! # Storage layout
//! - Instance storage: pool configuration (tokens, fee).
//! - Persistent storage: reserves, total shares, per-provider share balances.
//!
//! # Share math
//! - First deposit: `total_shares = isqrt(amount_a * amount_b)`; the first
//!   provider receives `total_shares - MINIMUM_LIQUIDITY`. The
//!   `MINIMUM_LIQUIDITY` shares are never credited to anyone, so they are
//!   permanently locked and their backing value can never be withdrawn.
//! - Later deposits: shares are minted proportionally to the smaller of the
//!   two deposit ratios, floor rounded (in the pool's favor).
//! - Removals: `amount = reserve * shares / total_shares`, floor rounded.
//!
//! # Swap math
//! `in_af = amount_in * (BPS - fee) / BPS` (floor),
//! `out = in_af * reserve_out / (reserve_in + in_af)` (floor).

#![no_std]

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, Address, Env,
    MuxedAddress, U256, Vec,
};

/// Minimum number of shares burned on the first deposit. Permanently locked.
pub const MINIMUM_LIQUIDITY: i128 = 1_000;
/// Denominator for fee basis points (10000 bps = 100%).
pub const BPS_DENOMINATOR: i128 = 10_000;
/// Maximum fee: 100 bps = 1%.
pub const MAX_FEE_BPS: i128 = 100;
/// Price scaling for `get_price` (7 decimals, matches native asset precision).
pub const PRICE_PRECISION: i128 = 10_000_000;

/// TTL rules for persistent entries: if the TTL has dropped below
/// `TTL_THRESHOLD` ledgers, extend it to `TTL_EXTEND_TO` ledgers.
const TTL_THRESHOLD: u32 = 100;
const TTL_EXTEND_TO: u32 = 1_000;

#[contracterror]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    IdenticalTokens = 2,
    InvalidAmount = 3,
    InsufficientLiquidity = 4,
    SlippageExceeded = 5,
    InvariantViolated = 6,
    MathOverflow = 7,
    InvalidFee = 8,
    UnknownToken = 9,
    InsufficientShares = 10,
    NotInitialized = 11,
}

#[contracttype]
pub struct Config {
    pub token_a: Address,
    pub token_b: Address,
    pub fee_bps: i128,
}

#[contracttype]
pub enum DataKey {
    ReserveA,
    ReserveB,
    TotalShares,
    Balance(Address),
}

pub type Result<T> = core::result::Result<T, Error>;

#[contract]
pub struct TidepoolPool;

#[contractimpl]
impl TidepoolPool {
    /// Initialize the pool. Callable once, normally by the factory.
    pub fn initialize(env: Env, token_a: Address, token_b: Address, fee_bps: i128) -> Result<()> {
        if env.storage().instance().has(&symbol_short!("CFG")) {
            return Err(Error::AlreadyInitialized);
        }
        if token_a == token_b {
            return Err(Error::IdenticalTokens);
        }
        if !(0..=MAX_FEE_BPS).contains(&fee_bps) {
            return Err(Error::InvalidFee);
        }
        let config = Config {
            token_a,
            token_b,
            fee_bps,
        };
        env.storage()
            .instance()
            .set(&symbol_short!("CFG"), &config);
        // Note: the instance storage entry's TTL is bumped automatically
        // whenever the contract executes, so no explicit extension is needed.
        Ok(())
    }

    // --------------------------------------------------------- liquidity

    pub fn add_liquidity(
        env: Env,
        provider: Address,
        amount_a_desired: i128,
        amount_b_desired: i128,
        amount_a_min: i128,
        amount_b_min: i128,
    ) -> Result<i128> {
        provider.require_auth();
        if amount_a_desired <= 0 || amount_b_desired <= 0 {
            return Err(Error::InvalidAmount);
        }
        if amount_a_min < 0 || amount_b_min < 0 {
            return Err(Error::InvalidAmount);
        }
        let config = get_config(&env)?;
        let reserve_a = get_reserve(&env, &DataKey::ReserveA);
        let reserve_b = get_reserve(&env, &DataKey::ReserveB);
        let total_shares = get_total_shares(&env);

        // Determine optimal deposit amounts from the current ratio.
        let (amount_a, amount_b);
        if reserve_a == 0 || reserve_b == 0 {
            // First deposit: use the desired amounts as-is.
            if total_shares != 0 {
                return Err(Error::InvariantViolated);
            }
            (amount_a, amount_b) = (amount_a_desired, amount_b_desired);
        } else if amount_b_desired
            >= mul_div(&env, amount_a_desired, reserve_b, reserve_a)?
                .ok_or(Error::MathOverflow)?
        {
            // b_desired is more than enough for a_desired; cap b.
            amount_a = amount_a_desired;
            amount_b = mul_div(&env, amount_a_desired, reserve_b, reserve_a)?
                .ok_or(Error::MathOverflow)?;
        } else {
            // a_desired is more than enough for b_desired; cap a.
            amount_b = amount_b_desired;
            amount_a = mul_div(&env, amount_b_desired, reserve_a, reserve_b)?
                .ok_or(Error::MathOverflow)?;
        }

        if amount_a < amount_a_min || amount_b < amount_b_min {
            return Err(Error::SlippageExceeded);
        }

        // Mint shares.
        let shares;
        if total_shares == 0 {
            let root = isqrt_checked(&env, amount_a, amount_b)?;
            if root <= MINIMUM_LIQUIDITY {
                return Err(Error::InsufficientLiquidity);
            }
            shares = root - MINIMUM_LIQUIDITY;
            set_total_shares(&env, root); // includes the burned MINIMUM_LIQUIDITY
        } else {
            // shares = min(a * total / reserve_a, b * total / reserve_b), floor.
            let sa = mul_div(&env, amount_a, total_shares, reserve_a)?
                .ok_or(Error::MathOverflow)?;
            let sb = mul_div(&env, amount_b, total_shares, reserve_b)?
                .ok_or(Error::MathOverflow)?;
            shares = sa.min(sb);
            if shares <= 0 {
                return Err(Error::InsufficientLiquidity);
            }
            set_total_shares(&env, total_shares + shares)?;
        }

        // Effects before interactions.
        let key = DataKey::Balance(provider.clone());
        let balance = get_balance(&env, &key) + shares;
        set_balance(&env, &key, balance)?;
        set_reserve(&env, DataKey::ReserveA, reserve_a + amount_a)?;
        set_reserve(&env, DataKey::ReserveB, reserve_b + amount_b)?;

        transfer_in(&env, &config.token_a, &provider, &env.current_contract_address(), amount_a)?;
        transfer_in(&env, &config.token_b, &provider, &env.current_contract_address(), amount_b)?;

        env.events().publish(
            (symbol_short!("ADD_LIQ"), provider, amount_a, amount_b),
            shares,
        );
        Ok(shares)
    }

    pub fn remove_liquidity(
        env: Env,
        provider: Address,
        shares: i128,
        amount_a_min: i128,
        amount_b_min: i128,
    ) -> Result<(i128, i128)> {
        provider.require_auth();
        if shares <= 0 {
            return Err(Error::InvalidAmount);
        }
        if amount_a_min < 0 || amount_b_min < 0 {
            return Err(Error::InvalidAmount);
        }
        let config = get_config(&env)?;
        let key = DataKey::Balance(provider.clone());
        let balance = get_balance(&env, &key);
        if balance < shares {
            return Err(Error::InsufficientShares);
        }
        let total_shares = get_total_shares(&env);
        let reserve_a = get_reserve(&env, &DataKey::ReserveA);
        let reserve_b = get_reserve(&env, &DataKey::ReserveB);

        // Floor rounding: the pool keeps the dust.
        let amount_a = mul_div(&env, reserve_a, shares, total_shares)?
            .ok_or(Error::MathOverflow)?;
        let amount_b = mul_div(&env, reserve_b, shares, total_shares)?
            .ok_or(Error::MathOverflow)?;
        if amount_a < amount_a_min || amount_b < amount_b_min {
            return Err(Error::SlippageExceeded);
        }
        if amount_a == 0 || amount_b == 0 {
            return Err(Error::InvalidAmount);
        }

        // Effects before interactions.
        set_balance(&env, &key, balance - shares)?;
        set_total_shares(&env, total_shares - shares)?;
        set_reserve(&env, DataKey::ReserveA, reserve_a - amount_a)?;
        set_reserve(&env, DataKey::ReserveB, reserve_b - amount_b)?;

        let pool = env.current_contract_address();
        transfer_out(&env, &config.token_a, &pool, &provider, amount_a)?;
        transfer_out(&env, &config.token_b, &pool, &provider, amount_b)?;

        env.events().publish(
            (symbol_short!("RM_LIQ"), provider, amount_a, amount_b),
            shares,
        );
        Ok((amount_a, amount_b))
    }

    // ------------------------------------------------------------- swap

    pub fn swap(
        env: Env,
        trader: Address,
        token_in: Address,
        amount_in: i128,
        min_amount_out: i128,
    ) -> Result<i128> {
        trader.require_auth();
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        if min_amount_out < 0 {
            return Err(Error::InvalidAmount);
        }
        let config = get_config(&env)?;

        let (token_out, reserve_in, reserve_out, is_a_in);
        if token_in == config.token_a {
            token_out = config.token_b.clone();
            reserve_in = get_reserve(&env, &DataKey::ReserveA);
            reserve_out = get_reserve(&env, &DataKey::ReserveB);
            is_a_in = true;
        } else if token_in == config.token_b {
            token_out = config.token_a.clone();
            reserve_in = get_reserve(&env, &DataKey::ReserveB);
            reserve_out = get_reserve(&env, &DataKey::ReserveA);
            is_a_in = false;
        } else {
            return Err(Error::UnknownToken);
        }
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }

        // Fee is taken on the input, rounded in the pool's favor.
        let amount_in_after_fee =
            mul_div(&env, amount_in, BPS_DENOMINATOR - config.fee_bps, BPS_DENOMINATOR)?
                .ok_or(Error::MathOverflow)?;

        // amount_out = in_af * r_out / (r_in + in_af), floor.
        let amount_out = U256::from_u128(&env, amount_in_after_fee as u128)
            .mul(&U256::from_u128(&env, reserve_out as u128))
            .div(&U256::from_u128(
                &env,
                (reserve_in as u128)
                    .checked_add(amount_in_after_fee as u128)
                    .ok_or(Error::MathOverflow)?,
            ))
            .to_u128()
            .ok_or(Error::MathOverflow)? as i128;

        if amount_out == 0 {
            return Err(Error::InvalidAmount);
        }
        if amount_out < min_amount_out {
            return Err(Error::SlippageExceeded);
        }

        let new_reserve_in = reserve_in
            .checked_add(amount_in)
            .ok_or(Error::MathOverflow)?;
        let new_reserve_out = reserve_out
            .checked_sub(amount_out)
            .ok_or(Error::MathOverflow)?;
        if new_reserve_out <= 0 {
            return Err(Error::InvariantViolated);
        }

        // Assert k never decreases.
        let old_k = mul_u128(&env, reserve_in as u128, reserve_out as u128)?;
        let new_k = mul_u128(&env, new_reserve_in as u128, new_reserve_out as u128)?;
        if new_k < old_k {
            return Err(Error::InvariantViolated);
        }

        // Effects before interactions.
        if is_a_in {
            set_reserve(&env, DataKey::ReserveA, new_reserve_in)?;
            set_reserve(&env, DataKey::ReserveB, new_reserve_out)?;
        } else {
            set_reserve(&env, DataKey::ReserveB, new_reserve_in)?;
            set_reserve(&env, DataKey::ReserveA, new_reserve_out)?;
        }

        let pool = env.current_contract_address();
        transfer_in(&env, &token_in, &trader, &pool, amount_in)?;
        transfer_out(&env, &token_out, &pool, &trader, amount_out)?;

        env.events().publish(
            (symbol_short!("SWAP"), trader, token_in, amount_in),
            amount_out,
        );
        Ok(amount_out)
    }

    // ------------------------------------------------------------ views

    pub fn get_reserves(env: Env) -> Result<(i128, i128)> {
        get_config(&env)?;
        Ok((
            get_reserve(&env, &DataKey::ReserveA),
            get_reserve(&env, &DataKey::ReserveB),
        ))
    }

    /// Price of `token_in` in the other token, scaled by `PRICE_PRECISION`
    /// (7 decimals). Requires non-zero reserves.
    pub fn get_price(env: Env, token_in: Address) -> Result<i128> {
        let config = get_config(&env)?;
        let reserve_a = get_reserve(&env, &DataKey::ReserveA);
        let reserve_b = get_reserve(&env, &DataKey::ReserveB);
        if reserve_a <= 0 || reserve_b <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        if token_in == config.token_a {
            Ok(mul_div(&env, reserve_b, PRICE_PRECISION, reserve_a)?
                .ok_or(Error::MathOverflow)?)
        } else if token_in == config.token_b {
            Ok(mul_div(&env, reserve_a, PRICE_PRECISION, reserve_b)?
                .ok_or(Error::MathOverflow)?)
        } else {
            Err(Error::UnknownToken)
        }
    }

    /// Amount out (after fee) for a hypothetical swap, without state change.
    pub fn quote(env: Env, token_in: Address, amount_in: i128) -> Result<i128> {
        if amount_in <= 0 {
            return Err(Error::InvalidAmount);
        }
        let config = get_config(&env)?;
        let (reserve_in, reserve_out);
        if token_in == config.token_a {
            reserve_in = get_reserve(&env, &DataKey::ReserveA);
            reserve_out = get_reserve(&env, &DataKey::ReserveB);
        } else if token_in == config.token_b {
            reserve_in = get_reserve(&env, &DataKey::ReserveB);
            reserve_out = get_reserve(&env, &DataKey::ReserveA);
        } else {
            return Err(Error::UnknownToken);
        }
        if reserve_in <= 0 || reserve_out <= 0 {
            return Err(Error::InsufficientLiquidity);
        }
        let amount_in_after_fee =
            mul_div(&env, amount_in, BPS_DENOMINATOR - config.fee_bps, BPS_DENOMINATOR)?
                .ok_or(Error::MathOverflow)?;
        Ok(U256::from_u128(&env, amount_in_after_fee as u128)
            .mul(&U256::from_u128(&env, reserve_out as u128))
            .div(&U256::from_u128(
                &env,
                (reserve_in as u128)
                    .checked_add(amount_in_after_fee as u128)
                    .ok_or(Error::MathOverflow)?,
            ))
            .to_u128()
            .ok_or(Error::MathOverflow)? as i128)
    }

    pub fn get_shares(env: Env, provider: Address) -> Result<i128> {
        get_config(&env)?;
        Ok(get_balance(&env, &DataKey::Balance(provider)))
    }

    pub fn get_total_shares(env: Env) -> Result<i128> {
        get_config(&env)?;
        Ok(get_total_shares(&env))
    }

    pub fn get_tokens(env: Env) -> Result<Vec<Address>> {
        let config = get_config(&env)?;
        let mut tokens = Vec::new(&env);
        tokens.push_back(config.token_a);
        tokens.push_back(config.token_b);
        Ok(tokens)
    }

    pub fn get_fee_bps(env: Env) -> Result<i128> {
        Ok(get_config(&env)?.fee_bps)
    }
}

// ------------------------------------------------------------- storage

fn get_config(env: &Env) -> Result<Config> {
    env.storage()
        .instance()
        .get(&symbol_short!("CFG"))
        .ok_or(Error::NotInitialized)
}

fn get_reserve(env: &Env, key: &DataKey) -> i128 {
    env.storage().persistent().get(key).unwrap_or(0)
}

fn set_reserve(env: &Env, key: DataKey, value: i128) -> Result<()> {
    let storage = env.storage().persistent();
    storage.set(&key, &value);
    storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    Ok(())
}

fn get_total_shares(env: &Env) -> i128 {
    env.storage()
        .persistent()
        .get(&DataKey::TotalShares)
        .unwrap_or(0)
}

fn set_total_shares(env: &Env, value: i128) -> Result<()> {
    if value < 0 {
        return Err(Error::InvariantViolated);
    }
    let key = DataKey::TotalShares;
    let storage = env.storage().persistent();
    storage.set(&key, &value);
    storage.extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    Ok(())
}

fn get_balance(env: &Env, key: &DataKey) -> i128 {
    env.storage().persistent().get(key).unwrap_or(0)
}

fn set_balance(env: &Env, key: &DataKey, value: i128) -> Result<()> {
    if value < 0 {
        return Err(Error::InvariantViolated);
    }
    let storage = env.storage().persistent();
    storage.set(key, &value);
    storage.extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
    Ok(())
}

// ---------------------------------------------------------------- math

/// (a * b) / d computed exactly in 256 bits, floor rounded.
/// Returns None if the result does not fit in i128.
fn mul_div(env: &Env, a: i128, b: i128, d: i128) -> Result<Option<i128>> {
    if d <= 0 {
        return Ok(None);
    }
    if a < 0 || b < 0 {
        return Ok(None);
    }
    let prod = mul_u128(env, a as u128, b as u128)?;
    Ok(prod
        .div(&U256::from_u128(env, d as u128))
        .to_u128()
        .map(|v| v as i128))
}

/// a * b in 256 bits. Errors on overflow of the 256-bit product, which is
/// impossible for two positive i128 values.
fn mul_u128(env: &Env, a: u128, b: u128) -> Result<U256> {
    U256::from_u128(env, a)
        .checked_mul(&U256::from_u128(env, b))
        .ok_or(Error::MathOverflow)
}

/// isqrt(amount_a * amount_b), i.e. the integer square root of the product.
/// Returns floor(sqrt(a * b)) as long as it fits in i128.
fn isqrt_checked(env: &Env, a: i128, b: i128) -> Result<i128> {
    if a <= 0 || b <= 0 {
        return Err(Error::InvalidAmount);
    }
    let prod = mul_u128(env, a as u128, b as u128)?;
    Ok(sqrt_u256(env, &prod) as i128)
}

/// Integer square root of a U256 value, floor rounded.
fn sqrt_u256(env: &Env, n: &U256) -> u128 {
    // The result of interest is always < 2^127 (product of two positive
    // i128 values is < 2^254).
    let mut lo: u128 = 0;
    let mut hi: u128 = 1u128 << 127;
    while lo < hi {
        let mid = lo + (hi - lo) / 2 + 1;
        let m = U256::from_u128(env, mid);
        if m.mul(&m) <= *n {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

// ------------------------------------------------------------ transfers

use soroban_sdk::token;

fn transfer_in(env: &Env, token: &Address, from: &Address, to: &Address, amount: i128) -> Result<()> {
    token::Client::new(env, token).transfer_from(to, from, to, &amount);
    Ok(())
}

fn transfer_out(env: &Env, token: &Address, from: &Address, to: &Address, amount: i128) -> Result<()> {
    token::Client::new(env, token).transfer(from, &MuxedAddress::from(to.clone()), &amount);
    Ok(())
}
