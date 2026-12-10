#![no_std]

//! Pi BNPL Escrow — Buy Now, Pay Later with a volatility collar.
//!
//! A Soroban contract that runs Pi-denominated installment plans whose
//! obligations are denominated in *value* (USD-equivalent micro-units)
//! against a recorded origination reference price, settled in Pi only.
//!
//! Settlement mechanics per tranche (see README.md for the full spec):
//!   * The Pi amount due floats with the spot price inside a ±band collar
//!     around the reference price: `ceil(value / effective_price)`.
//!   * Below the band floor the buyer's Pi amount freezes at the band edge
//!     (their maximum exposure is known at signing); the merchant is topped
//!     up to `(1 − band)` of tranche value from the Volatility Reserve
//!     (a reserve address that pre-approves this contract), bounded by the
//!     reserve's balance and allowance. Shortfall beyond the reserve is
//!     reported in the outcome, never hidden.
//!   * Above the band cap the merchant receives exactly tranche value in Pi
//!     at spot; the surplus Pi goes to the reserve — bull runs fund crash
//!     protection (countercyclical by construction).
//!   * Missed charges inside the grace window retry on the next process
//!     call; past grace they mark the plan `Defaulted` with an event, so
//!     evasion leaves evidence instead of silently vanishing.
//!
//! Trust assumptions, stated plainly: the reference price is recorded at
//! origination; the spot price passed to `process_plan` should come from
//! the configured oracle when one is set (its auth is then required), and
//! is in any case clamped by the band so a manipulated price can only move
//! outcomes within the collar. The buyer can revoke their token allowance
//! at any time (standard Stellar asset semantics) — revocation is itself
//! detectable by the next process call and lands as evidenced default.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token::TokenClient, Address,
    Env, Vec,
};

// ---------------------------------------------------------------------------
// TTL constants (~5 s per ledger), mirroring the subscription contract.
// ---------------------------------------------------------------------------
const INSTANCE_TTL_THRESHOLD: u32 = 17_280; // ~1 day
const INSTANCE_TTL_EXTEND: u32 = 518_400; // ~30 days
const PERSISTENT_TTL_THRESHOLD: u32 = 17_280;
const PERSISTENT_TTL_EXTEND_MIN: u32 = 518_400; // ~30 days floor
const SECS_PER_LEDGER: u64 = 5;
const STROOP: i128 = 10_000_000; // token base units per Pi (7 decimals)
const BPS_DENOM: i128 = 10_000;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum ContractError {
    InvalidAmount = 1,
    InvalidTranches = 2,
    InvalidPrice = 3,
    InvalidBand = 4,
    PlanNotFound = 5,
    Unauthorized = 6,
    PlanClosed = 7,
    SameParty = 8,
    TimestampOverflow = 9,
    InvalidPeriod = 10,
    GuarantorIsBuyer = 11,
}

// ---------------------------------------------------------------------------
// Storage keys
// ---------------------------------------------------------------------------
#[derive(Clone)]
#[contracttype]
pub enum DataKey {
    // Instance storage
    Admin,
    Token,
    Reserve,
    Oracle,
    NextPlanId,
    // Persistent storage
    Plan(u64),
    MerchantPlans(Address),
    BuyerPlans(Address),
}

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Debug)]
#[contracttype]
pub enum PlanStatus {
    Active,
    Completed,
    Defaulted,
    Cancelled,
}

#[derive(Clone, PartialEq, Debug)]
#[contracttype]
pub struct BnplPlan {
    pub plan_id: u64,
    pub merchant: Address,
    pub buyer: Address,
    pub guarantor: Option<Address>,
    /// Total financed value in micro-USD (10^-6 USD units) at origination.
    pub total_value_micro: i128,
    pub tranche_count: u32,
    pub paid_count: u32,
    pub missed_count: u32,
    /// Origination reference price, micro-USD per Pi (10^6 = $1.00).
    pub reference_price_micro: i128,
    /// Collar half-width in basis points (2000 = ±20%).
    pub band_bps: u32,
    pub period_secs: u64,
    pub grace_secs: u64,
    pub next_due_ts: u64,
    pub status: PlanStatus,
    pub created_at: u64,
}

#[derive(Clone, PartialEq, Debug)]
#[contracttype]
pub struct ProcessOutcome {
    pub plan_id: u64,
    pub charged: bool,
    pub defaulted: bool,
    pub pi_due: i128,
    pub merchant_pi: i128,
    pub reserve_draw_pi: i128,
    pub surplus_pi: i128,
    pub residual_value_micro: i128,
    pub paid_count: u32,
    pub status: PlanStatus,
}

#[derive(Clone, PartialEq, Debug)]
#[contracttype]
pub struct BatchResult {
    pub charged: u32,
    pub failed: u32,
    pub skipped: u32,
    pub total: u32,
}

// ---------------------------------------------------------------------------
// Contract
// ---------------------------------------------------------------------------
#[contract]
pub struct PiBnplEscrow;

// ---------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------
fn bump_instance(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND);
}

fn ttl_extend_for_period(period_secs: u64) -> u32 {
    let ledgers = period_secs.saturating_mul(2) / SECS_PER_LEDGER;
    let capped = if ledgers > u32::MAX as u64 {
        u32::MAX
    } else {
        ledgers as u32
    };
    core::cmp::max(capped, PERSISTENT_TTL_EXTEND_MIN)
}

fn bump_persistent(env: &Env, key: &DataKey, period_secs: u64) {
    env.storage().persistent().extend_ttl(
        key,
        PERSISTENT_TTL_THRESHOLD,
        ttl_extend_for_period(period_secs),
    );
}

fn next_plan_id(env: &Env) -> u64 {
    let id: u64 = env
        .storage()
        .instance()
        .get(&DataKey::NextPlanId)
        .unwrap_or(0);
    env.storage()
        .instance()
        .set(&DataKey::NextPlanId, &(id + 1));
    id
}

fn get_token(env: &Env) -> Address {
    env.storage().instance().get(&DataKey::Token).unwrap()
}

fn get_admin(env: &Env) -> Address {
    env.storage().instance().get(&DataKey::Admin).unwrap()
}

fn ceil_div(a: i128, b: i128) -> i128 {
    (a + b - 1) / b
}

/// Tranche value in micro-USD: base share plus 1 micro for the first
/// `remainder` tranches (deterministic split, mirrors the JS engine).
fn tranche_value(plan: &BnplPlan, index: u32) -> i128 {
    let n = plan.tranche_count as i128;
    let base = plan.total_value_micro / n;
    let rem = plan.total_value_micro % n;
    if (index as i128) < rem {
        base + 1
    } else {
        base
    }
}

fn band_prices(plan: &BnplPlan) -> (i128, i128) {
    let band = plan.band_bps as i128;
    (
        (plan.reference_price_micro * (BPS_DENOM - band)) / BPS_DENOM,
        (plan.reference_price_micro * (BPS_DENOM + band)) / BPS_DENOM,
    )
}

/// Approve `amount` from `from` to this contract with a bucketed expiration
/// (same simulate/execute stability trick as the subscription contract).
fn do_approve(env: &Env, from: &Address, amount: i128, total_secs: u64) {
    let token = get_token(env);
    let token_client = TokenClient::new(env, &token);
    let contract_addr = env.current_contract_address();
    let ledgers = total_secs / SECS_PER_LEDGER;
    let capped_ledgers = if ledgers > u32::MAX as u64 {
        u32::MAX
    } else {
        ledgers as u32
    };
    let max_ttl = env.storage().max_ttl().saturating_sub(1);
    let capped_ledgers = core::cmp::min(capped_ledgers, max_ttl);
    const LEDGER_BUCKET: u32 = 720;
    let raw_expiration = env.ledger().sequence().saturating_add(capped_ledgers);
    let max_expiration = env.ledger().sequence().saturating_add(max_ttl);
    let capped = core::cmp::min(raw_expiration, max_expiration);
    let expiration_ledger = (capped / LEDGER_BUCKET) * LEDGER_BUCKET;
    token_client.approve(from, &contract_addr, &amount, &expiration_ledger);
    env.events().publish(
        (symbol_short!("approve"),),
        (from.clone(), amount, expiration_ledger, token),
    );
}

fn load_plan(env: &Env, plan_id: u64) -> Result<BnplPlan, ContractError> {
    let key = DataKey::Plan(plan_id);
    let plan: BnplPlan = env
        .storage()
        .persistent()
        .get(&key)
        .ok_or(ContractError::PlanNotFound)?;
    bump_persistent(env, &key, plan.period_secs);
    Ok(plan)
}

fn store_plan(env: &Env, plan: &BnplPlan) {
    let key = DataKey::Plan(plan.plan_id);
    env.storage().persistent().set(&key, plan);
    bump_persistent(env, &key, plan.period_secs);
}

fn empty_outcome(plan: &BnplPlan) -> ProcessOutcome {
    ProcessOutcome {
        plan_id: plan.plan_id,
        charged: false,
        defaulted: false,
        pi_due: 0,
        merchant_pi: 0,
        reserve_draw_pi: 0,
        surplus_pi: 0,
        residual_value_micro: 0,
        paid_count: plan.paid_count,
        status: plan.status,
    }
}

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------
#[contractimpl]
impl PiBnplEscrow {
    // ---- Constructor ------------------------------------------------------

    pub fn __constructor(env: Env, admin: Address, token: Address) {
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Token, &token);
        env.storage().instance().set(&DataKey::NextPlanId, &0u64);
        bump_instance(&env);
    }

    // ---- Admin ------------------------------------------------------------

    /// Set (or rotate) the Volatility Reserve address. The reserve holds
    /// token balance and pre-approves this contract for top-up draws.
    pub fn set_reserve(env: Env, reserve: Address) {
        let admin = get_admin(&env);
        admin.require_auth();
        env.storage().instance().set(&DataKey::Reserve, &reserve);
        bump_instance(&env);
        env.events().publish((symbol_short!("reserve"),), reserve);
    }

    /// Set (or clear, with `None`) the trusted price oracle. When set, only
    /// the oracle's auth may call `process_plan`/`process_plans`.
    pub fn set_oracle(env: Env, oracle: Option<Address>) {
        let admin = get_admin(&env);
        admin.require_auth();
        env.storage().instance().set(&DataKey::Oracle, &oracle);
        bump_instance(&env);
        env.events().publish((symbol_short!("oracle"),), oracle);
    }

    pub fn get_reserve(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::Reserve)
    }

    pub fn get_oracle(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::Oracle)
    }

    // ---- Plan origination -------------------------------------------------

    /// Open a BNPL plan and collect the first tranche from the buyer.
    ///
    /// The buyer pre-approves the maximum Pi exposure (every tranche at the
    /// band-floor price) to this contract; the first tranche is pulled
    /// immediately at the reference price. Later tranches are pulled by
    /// `process_plan` at due times at the clamped effective price.
    #[allow(clippy::too_many_arguments)]
    pub fn open_plan(
        env: Env,
        merchant: Address,
        buyer: Address,
        guarantor: Option<Address>,
        total_value_micro: i128,
        tranche_count: u32,
        reference_price_micro: i128,
        band_bps: u32,
        period_secs: u64,
        grace_secs: u64,
    ) -> Result<u64, ContractError> {
        if total_value_micro <= 0 {
            return Err(ContractError::InvalidAmount);
        }
        if tranche_count == 0 || tranche_count > 60 {
            return Err(ContractError::InvalidTranches);
        }
        if reference_price_micro <= 0 {
            return Err(ContractError::InvalidPrice);
        }
        if band_bps == 0 || band_bps > 9000 {
            return Err(ContractError::InvalidBand);
        }
        if period_secs == 0 {
            return Err(ContractError::InvalidPeriod);
        }
        if buyer == merchant {
            return Err(ContractError::SameParty);
        }
        if let Some(g) = &guarantor {
            if g == &buyer {
                return Err(ContractError::GuarantorIsBuyer);
            }
        }
        buyer.require_auth();

        let band = band_bps as i128;
        let floor_price =
            (reference_price_micro * (BPS_DENOM - band)) / BPS_DENOM;
        if floor_price <= 0 {
            return Err(ContractError::InvalidPrice);
        }

        // Maximum Pi exposure: every tranche priced at the band floor.
        let mut max_total_pi: i128 = 0;
        for i in 0..tranche_count {
            let n = tranche_count as i128;
            let base = total_value_micro / n;
            let rem = total_value_micro % n;
            let value_i = if (i as i128) < rem { base + 1 } else { base };
            max_total_pi += ceil_div(value_i * STROOP, floor_price);
        }

        let total_secs = period_secs
            .saturating_mul(tranche_count as u64)
            .saturating_add(grace_secs);
        do_approve(&env, &buyer, max_total_pi, total_secs);

        let token = get_token(&env);
        let token_client = TokenClient::new(&env, &token);

        let now = env.ledger().timestamp();
        let first_value = {
            let n = tranche_count as i128;
            let base = total_value_micro / n;
            let rem = total_value_micro % n;
            if rem > 0 { base + 1 } else { base }
        };
        let first_pi = ceil_div(first_value * STROOP, reference_price_micro);
        token_client.transfer_from(
            &env.current_contract_address(),
            &buyer,
            &merchant,
            &first_pi,
        );

        let plan_id = next_plan_id(&env);
        let next_due = now.checked_add(period_secs).ok_or(ContractError::TimestampOverflow)?;
        let complete = tranche_count == 1;
        let plan = BnplPlan {
            plan_id,
            merchant: merchant.clone(),
            buyer: buyer.clone(),
            guarantor,
            total_value_micro,
            tranche_count,
            paid_count: 1,
            missed_count: 0,
            reference_price_micro,
            band_bps,
            period_secs,
            grace_secs,
            next_due_ts: next_due,
            status: if complete {
                PlanStatus::Completed
            } else {
                PlanStatus::Active
            },
            created_at: now,
        };
        store_plan(&env, &plan);

        let m_key = DataKey::MerchantPlans(merchant.clone());
        let mut m_ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&m_key)
            .unwrap_or_else(|| Vec::new(&env));
        m_ids.push_back(plan_id);
        env.storage().persistent().set(&m_key, &m_ids);
        bump_persistent(&env, &m_key, period_secs);

        let b_key = DataKey::BuyerPlans(buyer.clone());
        let mut b_ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&b_key)
            .unwrap_or_else(|| Vec::new(&env));
        b_ids.push_back(plan_id);
        env.storage().persistent().set(&b_key, &b_ids);
        bump_persistent(&env, &b_key, period_secs);

        bump_instance(&env);
        env.events().publish((symbol_short!("plan_open"),), plan.clone());
        Ok(plan_id)
    }

    // ---- Settlement -------------------------------------------------------

    fn process_one(
        env: &Env,
        plan_id: u64,
        price_micro: i128,
    ) -> Result<ProcessOutcome, ContractError> {
        let mut plan = load_plan(env, plan_id)?;
        if plan.status != PlanStatus::Active {
            return Ok(empty_outcome(&plan));
        }
        let now = env.ledger().timestamp();
        if now < plan.next_due_ts {
            return Ok(empty_outcome(&plan));
        }
        if price_micro <= 0 {
            return Err(ContractError::InvalidPrice);
        }

        let (floor_price, cap_price) = band_prices(&plan);
        let effective = if price_micro < floor_price {
            floor_price
        } else if price_micro > cap_price {
            cap_price
        } else {
            price_micro
        };
        let value_i = tranche_value(&plan, plan.paid_count);
        let pi_due = ceil_div(value_i * STROOP, effective);

        let token = get_token(&env);
        let token_client = TokenClient::new(&env, &token);
        let contract_addr = env.current_contract_address();

        let allowance = token_client.allowance(&plan.buyer, &contract_addr);
        let balance = token_client.balance(&plan.buyer);
        if allowance < pi_due || balance < pi_due {
            // Missed charge: inside grace it stays retryable; past grace it
            // is evidenced default. Either way the failure is on record.
            if now <= plan.next_due_ts.saturating_add(plan.grace_secs) {
                plan.missed_count += 1;
                store_plan(env, &plan);
                env.events().publish(
                    (symbol_short!("chg_fail"),),
                    (plan.buyer.clone(), plan.plan_id, plan.missed_count),
                );
                let mut out = empty_outcome(&plan);
                out.pi_due = pi_due;
                return Ok(out);
            }
            plan.status = PlanStatus::Defaulted;
            store_plan(env, &plan);
            env.events().publish(
                (symbol_short!("plan_def"),),
                (plan.buyer.clone(), plan.plan_id, pi_due),
            );
            let mut out = empty_outcome(&plan);
            out.defaulted = true;
            out.pi_due = pi_due;
            return Ok(out);
        }

        // Fail fast on schedule overflow before moving any funds.
        let new_next_due = plan
            .next_due_ts
            .checked_add(plan.period_secs)
            .ok_or(ContractError::TimestampOverflow)?;

        let spot_value = (pi_due * price_micro) / STROOP;
        let guaranteed = (value_i * (BPS_DENOM - plan.band_bps as i128)) / BPS_DENOM;
        let reserve: Option<Address> = env.storage().instance().get(&DataKey::Reserve);

        let (merchant_pi, surplus_pi) = match &reserve {
            Some(_) if spot_value > value_i => {
                let merchant_amount = (value_i * STROOP) / price_micro;
                (merchant_amount, pi_due - merchant_amount)
            }
            _ => (pi_due, 0i128),
        };

        // Reserve top-up toward the guaranteed floor, bounded by the
        // reserve's balance and its allowance to this contract.
        let mut draw_pi: i128 = 0;
        let mut residual_value: i128 = 0;
        if spot_value < guaranteed {
            if let Some(reserve_addr) = &reserve {
                let needed_value = guaranteed - spot_value;
                let needed_pi = ceil_div(needed_value * STROOP, price_micro);
                let avail = core::cmp::min(
                    token_client.balance(reserve_addr),
                    token_client.allowance(reserve_addr, &contract_addr),
                );
                draw_pi = if needed_pi < avail { needed_pi } else { avail };
                if draw_pi > 0 {
                    let drawn = matches!(
                        token_client.try_transfer_from(
                            &contract_addr,
                            reserve_addr,
                            &plan.merchant,
                            &draw_pi,
                        ),
                        Ok(Ok(()))
                    );
                    if !drawn {
                        draw_pi = 0;
                    }
                }
                let drawn_value = (draw_pi * price_micro) / STROOP;
                if guaranteed > spot_value + drawn_value {
                    residual_value = guaranteed - (spot_value + drawn_value);
                }
            } else {
                residual_value = guaranteed - spot_value;
            }
        }

        token_client.transfer_from(&contract_addr, &plan.buyer, &plan.merchant, &merchant_pi);
        if surplus_pi > 0 {
            if let Some(reserve_addr) = &reserve {
                token_client.transfer_from(&contract_addr, &plan.buyer, reserve_addr, &surplus_pi);
            }
        }

        plan.paid_count += 1;
        plan.next_due_ts = new_next_due;
        if plan.paid_count >= plan.tranche_count {
            plan.status = PlanStatus::Completed;
        }
        store_plan(env, &plan);
        bump_instance(env);

        env.events().publish(
            (symbol_short!("charge"),),
            (
                plan.buyer.clone(),
                plan.plan_id,
                pi_due,
                merchant_pi,
                draw_pi,
                surplus_pi,
            ),
        );
        if plan.status == PlanStatus::Completed {
            env.events().publish((symbol_short!("plan_done"),), plan.plan_id);
        }

        Ok(ProcessOutcome {
            plan_id: plan.plan_id,
            charged: true,
            defaulted: false,
            pi_due,
            merchant_pi,
            reserve_draw_pi: draw_pi,
            surplus_pi,
            residual_value_micro: residual_value,
            paid_count: plan.paid_count,
            status: plan.status,
        })
    }

    /// Process one plan at the given spot price (micro-USD per Pi).
    /// Permissionless keepers may call this when an oracle is not set;
    /// with an oracle configured, only the oracle's auth is accepted.
    pub fn process_plan(
        env: Env,
        plan_id: u64,
        price_micro: i128,
    ) -> Result<ProcessOutcome, ContractError> {
        if let Some(oracle) = env.storage().instance().get::<_, Address>(&DataKey::Oracle) {
            oracle.require_auth();
        }
        bump_instance(&env);
        Self::process_one(&env, plan_id, price_micro)
    }

    /// Batch-process plans; one bad plan never reverts the batch.
    pub fn process_plans(
        env: Env,
        plan_ids: Vec<u64>,
        price_micro: i128,
    ) -> Result<BatchResult, ContractError> {
        if let Some(oracle) = env.storage().instance().get::<_, Address>(&DataKey::Oracle) {
            oracle.require_auth();
        }
        bump_instance(&env);
        let total = plan_ids.len() as u32;
        let mut charged: u32 = 0;
        let mut failed: u32 = 0;
        let mut skipped: u32 = 0;
        for i in 0..plan_ids.len() {
            let pid = plan_ids.get(i).unwrap();
            match Self::process_one(&env, pid, price_micro) {
                Ok(out) => {
                    if out.charged {
                        charged += 1;
                    } else if out.defaulted {
                        failed += 1;
                    } else {
                        skipped += 1;
                    }
                }
                Err(_) => failed += 1,
            }
        }
        Ok(BatchResult {
            charged,
            failed,
            skipped,
            total,
        })
    }

    // ---- Cancellation -----------------------------------------------------

    /// Buyer cancels future pulls. Already-settled tranches stand; the
    /// cancellation itself is the on-record evidence for off-chain recourse
    /// (guarantor/passport consequences live in the evidence layer).
    pub fn cancel_plan(env: Env, plan_id: u64, buyer: Address) -> Result<PlanStatus, ContractError> {
        let mut plan = load_plan(&env, plan_id)?;
        if plan.buyer != buyer {
            return Err(ContractError::Unauthorized);
        }
        buyer.require_auth();
        if plan.status != PlanStatus::Active {
            return Ok(plan.status);
        }
        plan.status = PlanStatus::Cancelled;
        store_plan(&env, &plan);
        bump_instance(&env);
        env.events().publish((symbol_short!("cancel"),), (buyer, plan_id));
        Ok(PlanStatus::Cancelled)
    }

    // ---- Queries ----------------------------------------------------------

    pub fn get_plan(env: Env, plan_id: u64) -> Result<BnplPlan, ContractError> {
        load_plan(&env, plan_id)
    }

    pub fn get_merchant_plans(env: Env, merchant: Address) -> Vec<u64> {
        let key = DataKey::MerchantPlans(merchant);
        let ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(&env));
        bump_persistent(&env, &key, SECS_PER_LEDGER * PERSISTENT_TTL_EXTEND_MIN as u64 / 2);
        ids
    }

    pub fn get_buyer_plans(env: Env, buyer: Address) -> Vec<u64> {
        let key = DataKey::BuyerPlans(buyer);
        let ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(&env));
        bump_persistent(&env, &key, SECS_PER_LEDGER * PERSISTENT_TTL_EXTEND_MIN as u64 / 2);
        ids
    }
}

#[cfg(test)]
mod test;
