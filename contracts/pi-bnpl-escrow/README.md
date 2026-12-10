# Pi BNPL Escrow Contract

A Soroban smart contract for **Buy Now, Pay Later on Pi Network**: a
value-denominated installment plan settled in Pi only, where the Pi amount
per tranche floats with the spot price inside a ±band collar around the
origination reference price, a fee-funded Volatility Reserve absorbs
crash-side shortfalls up to a guaranteed floor, and moon-side surpluses
flow back into that reserve. Built directly on the patterns of the
[subscription contract](../subscription/) (allowance pre-approval,
keeper-processed charges, persistent storage with TTL management,
graceful per-plan failure isolation) — this contract is the settlement
rail that contract's pull-payment model was missing for financed purchases.

Reference implementation of the CoreGuard BNPL collar
(`cg-pi-bnpl/1` server engine, mirrored in JavaScript), written from
scratch for Soroban/Pi. WASM verified: builds with
`cargo build --release --target wasm32-unknown-unknown`
(38,420 bytes; sha256 `06ce817d…c79d73` at time of writing, toolchain
1.89.0, soroban-sdk 22.0.x). Native tests: 8/8 passing
(`cargo test`), including crash-top-up, moon-surplus, evidenced default,
and batch isolation scenarios.

## Table of Contents

- [Overview](#overview)
- [Architecture](#architecture)
- [Data Model](#data-model)
- [Contract API](#contract-api)
- [Settlement Flow](#settlement-flow)
- [Access Control](#access-control)
- [Events](#events)
- [Error Codes](#error-codes)
- [Storage Layout & TTL](#storage-layout--ttl)
- [Trust Assumptions](#trust-assumptions)

---

## Overview

1. **Merchant and buyer** agree a purchase price in USD-equivalent value.
   The buyer opens a plan (`open_plan`): tranche count, period, grace,
   band, and the origination reference price are recorded, the buyer
   pre-approves the contract for the maximum Pi exposure (every tranche
   priced at the band floor), and the first tranche is pulled immediately
   at the reference price to the merchant.
2. **Anyone (or the configured oracle)** calls `process_plan` at each due
   date with the current spot price (micro-USD per Pi). The effective
   price clamps to the collar; the Pi due is `ceil(value / effective)`.
3. **Inside the band** the merchant receives the full tranche value in Pi
   at spot. **Below the floor** the buyer's Pi amount freezes at the band
   edge (their signing-day maximum) and the reserve tops the merchant up
   to `(1 − band)` of tranche value, bounded by reserve balance and
   allowance; any residue is reported in the outcome. **Above the cap**
   the merchant receives exactly tranche value in Pi at spot and the
   surplus Pi is transferred to the reserve.
4. **Missed charges** retry inside the grace window; past grace they mark
   the plan `Defaulted` with an on-chain event — evidenced default, never
   a silent disappearance. There is no charge drift: `next_due_ts` always
   advances by exactly `period_secs`.

Key properties:

- **No unsecured tail inside the band by construction** — the buyer's
  pre-approval covers the maximum Pi obligation, so a pull can only fail
  on balance/allowance revocation, which is itself detected and recorded.
- **Countercyclical reserve** — moon surpluses credit the reserve in the
  same mechanism that draws it down in crashes.
- **Bounded price manipulation** — a manipulated spot price can only move
  outcomes within the collar; beyond it, amounts freeze at band edges.

---

## Architecture

```
Buyer                  Contract                   Token            Merchant      Reserve
  |                        |                         |                  |            |
  |-- open_plan ---------->|                         |                  |            |
  |                        |-- approve(max Pi) ----->|                  |            |
  |                        |-- transfer_from(first) -------------------->|            |
  |                        |                         |                  |            |
  |   (time passes; keeper or oracle calls process_plan at each due date)          |
  |                        |-- transfer_from(pi_due split): merchant_pi ---------->|
  |                        |   surplus_pi ------------------------------------------>|
  |                        |   topup (draw) <----------------------------------------|
  |<-- events: charge / chg_fail / plan_def / plan_done ----------------------------|
```

---

## Data Model

### BnplPlan

| Field | Type | Description |
| --- | --- | --- |
| `plan_id` | `u64` | Auto-incremented unique identifier |
| `merchant` | `Address` | Seller receiving settlements |
| `buyer` | `Address` | Buyer whose allowance funds pulls |
| `guarantor` | `Option<Address>` | Optional first-loss guarantor (evidence/recourse anchor) |
| `total_value_micro` | `i128` | Financed value in micro-USD at origination |
| `tranche_count` | `u32` | Number of installments (1–60) |
| `paid_count` | `u32` | Tranches settled so far (first pulls at open) |
| `missed_count` | `u32` | Failed attempts inside grace windows |
| `reference_price_micro` | `i128` | Origination USD-per-Pi price, micro units |
| `band_bps` | `u32` | Collar half-width in basis points (2000 = ±20%) |
| `period_secs` | `u64` | Seconds between tranches |
| `grace_secs` | `u64` | Retry window before evidenced default |
| `next_due_ts` | `u64` | Next settlement time (no drift) |
| `status` | `PlanStatus` | Active / Completed / Defaulted / Cancelled |
| `created_at` | `u64` | Ledger timestamp at origination |

Tranche values split deterministically: base share for all, +1 micro-USD
to the first `remainder` tranches (identical to the JS engine).

### ProcessOutcome

| Field | Type | Description |
| --- | --- | --- |
| `plan_id` | `u64` | Plan settled |
| `charged` | `bool` | Whether funds moved |
| `defaulted` | `bool` | Whether this call marked evidenced default |
| `pi_due` | `i128` | Buyer Pi amount at the effective (clamped) price |
| `merchant_pi` | `i128` | Pi transferred to merchant for this tranche |
| `reserve_draw_pi` | `i128` | Pi drawn from reserve to the merchant |
| `surplus_pi` | `i128` | Pi transferred to reserve from moon surplus |
| `residual_value_micro` | `i128` | Guaranteed-floor shortfall beyond reserve (reported, not hidden) |
| `paid_count` | `u32` | Tranches settled after this call |
| `status` | `PlanStatus` | Plan status after this call |

---

## Contract API

### Constructor

`__constructor(admin: Address, token: Address)` — stores admin, token
(the Pi native asset / SAC), initializes plan counter.

### Admin

- `set_reserve(reserve: Address)` — admin only. The reserve holds token
  balance and pre-approves this contract for top-up draws.
- `set_oracle(oracle: Option<Address>)` — admin only. When set, only the
  oracle's auth may call settlement functions.
- `get_reserve()`, `get_oracle()` — views.

### Origination

`open_plan(merchant, buyer, guarantor, total_value_micro, tranche_count,
reference_price_micro, band_bps, period_secs, grace_secs) -> u64`
— buyer auth required. Validates amounts/band/parties, approves the
maximum Pi exposure (all tranches at the band-floor price) from the buyer
to this contract, pulls the first tranche at the reference price to the
merchant, indexes the plan under merchant and buyer, emits `plan_open`.

### Settlement

- `process_plan(plan_id, price_micro) -> ProcessOutcome` — settle one due
  tranche at the given spot price (micro-USD per Pi). See Settlement Flow.
- `process_plans(plan_ids: Vec<u64>, price_micro) -> BatchResult` —
  batch variant; one failing plan never reverts the batch
  (charged / failed / skipped counts, mirroring the subscription
  contract's `process`).

### Cancellation

`cancel_plan(plan_id, buyer) -> PlanStatus` — buyer auth required and
must match the plan's buyer. Stops future pulls; settled tranches stand.
Cancellation is itself on-record evidence.

### Queries

`get_plan(plan_id)`, `get_merchant_plans(merchant)`, `get_buyer_plans(buyer)`.

---

## Settlement Flow

Per due tranche, with `P0` the reference price, `P` the spot price,
`F = P0·(1−band)`, `C = P0·(1+band)`, `V` the tranche value:

1. Effective price `E = clamp(P, F, C)`; buyer due
   `pi_due = ceil(V · 10^7 / E)` (stroops).
2. Spot value `S = floor(pi_due · P / 10^7)` micro-USD.
3. Merchant Pi: if `S > V`, merchant receives `floor(V · 10^7 / P)` and the
   surplus `pi_due − merchant_pi` goes to the reserve; else merchant
   receives all of `pi_due`.
4. Guarantee floor `(1−band)·V`: if `S < floor`, the reserve tops up
   `ceil((floor − S) · 10^7 / P)` stroops, bounded by reserve balance and
   allowance; any remainder is returned as `residual_value_micro`.
5. `paid_count` increments; `next_due_ts += period_secs` exactly (no
   drift); at `paid_count == tranche_count` the plan completes.

If allowance or balance is below `pi_due`: inside grace the attempt is
recorded (`chg_fail`, retryable); past grace the plan becomes
`Defaulted` (`plan_def` event) — evidenced, on-chain, and portable as
evidence to any verifier.

---

## Access Control

- **Admin**: sets reserve and oracle. Nothing else is admin-gated;
  settlement is intentionally callable by keepers (funds only ever move
  buyer → merchant/reserve by the formula), and with an oracle configured
  the oracle's auth is required for settlement calls.
- **Buyer**: authorizes origination allowance and cancellation.
- **Merchant/buyer/guarantor** cannot redirect settlement destinations:
  they are fixed in the plan at origination.

---

## Events

| Topic | Payload | Meaning |
| --- | --- | --- |
| `approve` | (from, amount, expiration, token) | Allowance granted to this contract |
| `plan_open` | BnplPlan | Plan created, first tranche pulled |
| `charge` | (buyer, plan_id, pi_due, merchant_pi, draw, surplus) | Tranche settled |
| `chg_fail` | (buyer, plan_id, missed_count) | Attempt failed inside grace |
| `plan_def` | (buyer, plan_id, pi_due) | Evidenced default past grace |
| `plan_done` | plan_id | Final tranche settled |
| `cancel` | (buyer, plan_id) | Buyer cancelled |
| `reserve` | reserve address | Reserve rotated |
| `oracle` | Option<Address> | Price oracle configured/cleared |

---

## Error Codes

| Code | Name | Meaning |
| --- | --- | --- |
| 1 | `InvalidAmount` | Total value ≤ 0 |
| 2 | `InvalidTranches` | Tranche count outside 1–60 |
| 3 | `InvalidPrice` | Reference or spot price ≤ 0 (or band floor degenerates) |
| 4 | `InvalidBand` | Band outside 1–9000 bps |
| 5 | `PlanNotFound` | Unknown plan id |
| 6 | `Unauthorized` | Caller is not the required party |
| 7 | `PlanClosed` | (reserved in API surface) |
| 8 | `SameParty` | Buyer equals merchant |
| 9 | `TimestampOverflow` | Schedule arithmetic overflow — fails before funds move |
| 10 | `InvalidPeriod` | Period is zero |
| 11 | `GuarantorIsBuyer` | Guarantor equals buyer |

---

## Storage Layout & TTL

Instance storage: `Admin`, `Token`, `Reserve`, `Oracle`, `NextPlanId`.
Persistent storage: `Plan(plan_id)`, `MerchantPlans(address)`,
`BuyerPlans(address)`. TTLs follow the subscription contract's scheme
(threshold/extend pairs, period-derived bumps, instance bump on every
mutating call).

## Trust Assumptions

- **Price input**: `process_plan` takes the spot price as a parameter.
  With an oracle configured, only the oracle may submit it; without one,
  any caller may — but the collar clamps every outcome to the band, so a
  manipulated price can only shift value *within* the agreed band, never
  beyond either party's signed exposure.
- **Allowance revocation**: as with any Stellar asset allowance, the buyer
  can reduce/revoke their token approval. The contract detects this at the
  next due process (balance/allowance check) and records it — inside grace
  as a retryable miss, past grace as evidenced default. Revocation does not
  produce silent loss; it produces evidence, plus the guarantor/reserve
  recourse the plan was opened with.
- **Reserve custody**: the reserve address's balance and allowance bound
  top-ups. An underfunded reserve shrinks today's guarantee to whatever it
  can pay today, reported as residual — the contract never invents funds.
- **Catastrophe bound**: a systemic near-total collapse of the settlement
  asset cannot be made whole by any fee-funded reserve. The collar bounds
  ordinary and stressed-but-survivable moves, mutualizes the tail through
  the reserve, and stops new exposure via origination policy in the
  surrounding system. That bound is a feature of honesty, not a bug.
