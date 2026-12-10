#![cfg(test)]

use super::*;
use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    token::{StellarAssetClient, TokenClient as TestTokenClient},
    Address, Env,
};

const DAY: u64 = 86_400;
const PERIOD: u64 = 30 * DAY;
const GRACE: u64 = 7 * DAY;
const TOTAL_VALUE_MICRO: i128 = 1_000_000_000; // $1000 in micro-USD
const REF_PRICE_MICRO: i128 = 1_000_000; // $1.00 per Pi
const BAND_BPS: u32 = 2000; // ±20%
const TRANCHES: u32 = 4;
const BUYER_BALANCE: i128 = 1_000_000 * STROOP; // 1,000,000 Pi
const RESERVE_BALANCE: i128 = 100_000 * STROOP; // 100,000 Pi

#[allow(dead_code)]
struct Setup<'a> {
    env: Env,
    client: PiBnplEscrowClient<'a>,
    contract_addr: Address,
    admin: Address,
    buyer: Address,
    merchant: Address,
    reserve: Address,
    token: TestTokenClient<'a>,
    token_admin: StellarAssetClient<'a>,
}

fn setup() -> Setup<'static> {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let token_admin_addr = Address::generate(&env);
    let sac = env.register_stellar_asset_contract_v2(token_admin_addr.clone());
    let token_addr = sac.address();
    let token = TestTokenClient::new(&env, &token_addr);
    let token_admin = StellarAssetClient::new(&env, &token_addr);

    let contract_id = env.register(PiBnplEscrow, (&admin, &token_addr));
    let client = PiBnplEscrowClient::new(&env, &contract_id);

    let buyer = Address::generate(&env);
    let merchant = Address::generate(&env);
    let reserve = Address::generate(&env);

    token_admin.mint(&buyer, &BUYER_BALANCE);
    token_admin.mint(&reserve, &RESERVE_BALANCE);
    client.set_reserve(&reserve);
    // Reserve pre-approves the contract for top-up draws.
    token.approve(&reserve, &contract_id, &RESERVE_BALANCE, &6_000_000);

    Setup {
        env,
        client,
        contract_addr: contract_id,
        admin,
        buyer,
        merchant,
        reserve,
        token,
        token_admin,
    }
}

fn advance_time(env: &Env, timestamp: u64) {
    env.ledger().with_mut(|li| {
        li.timestamp = timestamp;
    });
}

fn open_default(s: &Setup) -> u64 {
    s.client.open_plan(
        &s.merchant,
        &s.buyer,
        &None,
        &TOTAL_VALUE_MICRO,
        &TRANCHES,
        &REF_PRICE_MICRO,
        &BAND_BPS,
        &PERIOD,
        &GRACE,
    )
}

#[test]
fn open_plan_pulls_first_tranche_and_approves_max_exposure() {
    let s = setup();
    let plan_id = open_default(&s);

    // First tranche at the reference price: $250 / $1 = 250 Pi.
    assert_eq!(s.token.balance(&s.merchant), 2_500_000_000);
    let plan = s.client.get_plan(&plan_id);
    assert_eq!(plan.paid_count, 1);
    assert_eq!(plan.status, PlanStatus::Active);
    assert_eq!(plan.next_due_ts, PERIOD);

    // Allowance covers every tranche at the band-floor price (4 × 312.5 Pi
    // = 1,250 Pi approved), minus the first tranche already pulled (250 Pi).
    let allowance = s.token.allowance(&s.buyer, &s.contract_addr);
    assert_eq!(allowance, 10_000_000_000, "remaining allowance {allowance}");
}

#[test]
fn process_inside_band_charges_at_spot_without_drift() {
    let s = setup();
    let plan_id = open_default(&s);
    let merchant_before = s.token.balance(&s.merchant);

    advance_time(&s.env, PERIOD + 60);
    let out = s.client.process_plan(&plan_id, &REF_PRICE_MICRO);

    assert!(out.charged);
    assert_eq!(out.pi_due, 2_500_000_000);
    assert_eq!(out.merchant_pi, 2_500_000_000);
    assert_eq!(out.reserve_draw_pi, 0);
    assert_eq!(s.token.balance(&s.merchant), merchant_before + 2_500_000_000);

    // No drift: next due is old_next + period exactly.
    let plan = s.client.get_plan(&plan_id);
    assert_eq!(plan.paid_count, 2);
    assert_eq!(plan.next_due_ts, 2 * PERIOD);
}

#[test]
fn process_before_due_is_a_noop() {
    let s = setup();
    let plan_id = open_default(&s);
    let out = s.client.process_plan(&plan_id, &REF_PRICE_MICRO);
    assert!(!out.charged);
    assert_eq!(s.client.get_plan(&plan_id).paid_count, 1);
}

#[test]
fn crash_below_floor_caps_buyer_and_tops_seller_from_reserve() {
    let s = setup();
    let plan_id = open_default(&s);
    let merchant_before = s.token.balance(&s.merchant);
    let reserve_before = s.token.balance(&s.reserve);

    advance_time(&s.env, PERIOD + 60);
    // Spot $0.05 vs reference $1: effective price clamps to the $0.80 floor.
    let out = s.client.process_plan(&plan_id, &50_000);

    assert!(out.charged);
    // Buyer capped at band edge: $250 / $0.80 = 312.5 Pi.
    assert_eq!(out.pi_due, 3_125_000_000);
    // Seller floored at 80% of $250 = $200: spot $15.625 + $184.375 top-up.
    assert_eq!(out.reserve_draw_pi, 36_875_000_000);
    assert_eq!(out.residual_value_micro, 0);
    assert_eq!(
        s.token.balance(&s.merchant),
        merchant_before + out.pi_due + out.reserve_draw_pi
    );
    assert_eq!(s.token.balance(&s.reserve), reserve_before - out.reserve_draw_pi);
}

#[test]
fn moon_above_cap_sends_surplus_to_reserve_not_merchant() {
    let s = setup();
    let plan_id = open_default(&s);
    let merchant_before = s.token.balance(&s.merchant);
    let reserve_before = s.token.balance(&s.reserve);

    advance_time(&s.env, PERIOD + 60);
    // Spot $10: effective price clamps to the $1.20 cap.
    let out = s.client.process_plan(&plan_id, &10_000_000);

    assert!(out.charged);
    assert_eq!(out.pi_due, 2_083_333_334);
    // Merchant receives exactly $250 of value at spot = 25 Pi; the rest of
    // the Pi due is surplus value banked by the reserve.
    assert_eq!(out.merchant_pi, 250_000_000);
    assert_eq!(out.surplus_pi, 2_083_333_334 - 250_000_000);
    assert_eq!(s.token.balance(&s.merchant), merchant_before + 250_000_000);
    assert_eq!(s.token.balance(&s.reserve), reserve_before + out.surplus_pi);
}

#[test]
fn insufficient_funds_past_grace_marks_evidenced_default() {
    let s = setup();
    // Drain the buyer down to exactly the first tranche, then open.
    let poor = Address::generate(&s.env);
    s.token_admin.mint(&poor, &2_500_000_000);
    let plan_id = s.client.open_plan(
        &s.merchant,
        &poor,
        &None,
        &TOTAL_VALUE_MICRO,
        &TRANCHES,
        &REF_PRICE_MICRO,
        &BAND_BPS,
        &PERIOD,
        &GRACE,
    );

    // Inside grace: retryable miss, still Active.
    advance_time(&s.env, PERIOD + 60);
    let out1 = s.client.process_plan(&plan_id, &REF_PRICE_MICRO);
    assert!(!out1.charged && !out1.defaulted);
    assert_eq!(s.client.get_plan(&plan_id).status, PlanStatus::Active);

    // Past grace: evidenced default, recorded on-chain.
    advance_time(&s.env, PERIOD + GRACE + 60);
    let out2 = s.client.process_plan(&plan_id, &REF_PRICE_MICRO);
    assert!(!out2.charged && out2.defaulted);
    assert_eq!(s.client.get_plan(&plan_id).status, PlanStatus::Defaulted);
}

#[test]
fn cancel_by_buyer_stops_future_processing() {
    let s = setup();
    let plan_id = open_default(&s);
    let status = s.client.cancel_plan(&plan_id, &s.buyer);
    assert_eq!(status, PlanStatus::Cancelled);

    advance_time(&s.env, PERIOD + 60);
    let out = s.client.process_plan(&plan_id, &REF_PRICE_MICRO);
    assert!(!out.charged);
    assert_eq!(s.client.get_plan(&plan_id).paid_count, 1);
}

#[test]
fn batch_process_counts_outcomes_without_reverting() {
    let s = setup();
    let p1 = open_default(&s);
    let p2 = s.client.open_plan(
        &s.merchant,
        &s.buyer,
        &None,
        &TOTAL_VALUE_MICRO,
        &TRANCHES,
        &REF_PRICE_MICRO,
        &BAND_BPS,
        &PERIOD,
        &GRACE,
    );
    advance_time(&s.env, PERIOD + 60);
    let ids = soroban_sdk::vec![&s.env, p1, p2, 999_999];
    let result = s.client.process_plans(&ids, &REF_PRICE_MICRO);
    assert_eq!(result.charged, 2);
    assert_eq!(result.failed, 1); // unknown plan id counts as failed, batch survives
    assert_eq!(result.skipped, 0);
    assert_eq!(result.total, 3);
}
