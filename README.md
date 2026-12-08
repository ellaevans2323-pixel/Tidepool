# Tidepool

> Liquidity pools where the price moves like a tide with each trade.

Tidepool is a constant-product AMM (x·y = k) built on [Soroban](https://soroban.stellar.org), Stellar's smart contract platform. It consists of two contracts: a **Pool** contract that holds reserves and executes swaps, and a **Factory** contract that deploys and tracks pool instances.

---

## Table of Contents

- [Overview](#overview)
- [Contracts](#contracts)
  - [Pool](#pool)
  - [Factory](#factory)
- [Math](#math)
- [Getting Started](#getting-started)
  - [Prerequisites](#prerequisites)
  - [Build](#build)
  - [Test](#test)
- [Project Structure](#project-structure)
- [License](#license)

---

## Overview

| Feature | Detail |
|---|---|
| Invariant | x · y = k (constant product) |
| Fee | Configurable per pool, 0–100 bps (max 1%) |
| Share model | Geometric mean on first deposit; proportional on subsequent deposits |
| Rounding | Always in the pool's favor (floor) |
| Minimum liquidity | 1 000 shares permanently locked on first deposit |
| Platform | Soroban (Stellar) — `no_std` Rust |

---

## Contracts

### Pool

`contracts/pool`

Holds two token reserves and implements the full AMM lifecycle.

**Entry points**

| Function | Description |
|---|---|
| `initialize(token_a, token_b, fee_bps)` | One-time setup, normally called by the factory |
| `add_liquidity(provider, amount_a_desired, amount_b_desired, amount_a_min, amount_b_min)` | Deposit tokens and receive LP shares |
| `remove_liquidity(provider, shares, amount_a_min, amount_b_min)` | Burn LP shares and withdraw tokens |
| `swap(trader, token_in, amount_in, min_amount_out)` | Trade one token for the other |
| `quote(token_in, amount_in)` | Read-only: simulate a swap without state change |
| `get_reserves()` | Current reserve balances |
| `get_price(token_in)` | Spot price scaled to 7 decimal places |
| `get_shares(provider)` | LP share balance for an address |
| `get_total_shares()` | Total outstanding LP shares |
| `get_tokens()` | The two token addresses |
| `get_fee_bps()` | Fee in basis points |

**Storage**

| Scope | Keys |
|---|---|
| Instance | Pool config (tokens, fee) |
| Persistent | `ReserveA`, `ReserveB`, `TotalShares`, `Balance(Address)` |

Persistent entries auto-extend their TTL when written (threshold 100 ledgers → extend to 1 000 ledgers).

### Factory

`contracts/factory`

Deploys new Pool instances and maintains a registry of all pools.

---

## Math

**First deposit**

```
total_shares = floor(sqrt(amount_a × amount_b))
provider_shares = total_shares − MINIMUM_LIQUIDITY   # 1 000 shares burned
```

**Subsequent deposits**

```
shares = min(
  floor(amount_a × total_shares / reserve_a),
  floor(amount_b × total_shares / reserve_b)
)
```

**Removal**

```
amount = floor(reserve × shares / total_shares)
```

**Swap**

```
amount_in_after_fee = floor(amount_in × (10 000 − fee_bps) / 10 000)
amount_out = floor(amount_in_after_fee × reserve_out / (reserve_in + amount_in_after_fee))
```

All intermediate products use 256-bit arithmetic to prevent overflow.

---

## Getting Started

### Prerequisites

- Rust `1.74+` with the `wasm32-unknown-unknown` target
- [Soroban CLI](https://soroban.stellar.org/docs/getting-started/setup)

```bash
rustup target add wasm32-unknown-unknown
cargo install --locked soroban-cli
```

### Build

```bash
# Build both contracts
cargo build --release --target wasm32-unknown-unknown

# Or build individually
cargo build -p tidepool-pool    --release --target wasm32-unknown-unknown
cargo build -p tidepool-factory --release --target wasm32-unknown-unknown
```

Compiled `.wasm` files appear in `target/wasm32-unknown-unknown/release/`.

### Test

```bash
cargo test
```

---

## Project Structure

```
Tidepool/
├── Cargo.toml              # Workspace manifest
├── Cargo.lock
└── contracts/
    ├── pool/
    │   ├── Cargo.toml
    │   └── src/
    │       └── lib.rs      # Pool contract
    └── factory/
        ├── Cargo.toml
        └── src/
            └── lib.rs      # Factory contract
```

---

## License

This project is licensed under the [MIT License](LICENSE).
