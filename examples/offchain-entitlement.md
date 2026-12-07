# Off-chain entitlement checks for subscription services

A short end-to-end example for merchants integrating the subscription
contract (`contracts/subscription`, contract v1): register a service,
let subscribers subscribe, gate paid features on
`is_subscription_active`, and charge renewals with `process()` —
without ever putting a merchant key on a client.

This example follows the contract README's API exactly. It is a
starting point, not a substitute for it.

## 1. Register the service (merchant)

```rust
register_service(
    merchant,          // your app wallet (signs charges later)
    "CoreGuard Verify Pro",
    50_000_000,        // price: 5 Pi in stroops (7 decimals), per period
    2_592_000,         // period_secs: 30 days (monthly)
    1_209_600,         // trial_period_secs: 14 days (0 = no trial)
    3,                 // approve_periods: periods pre-approved at subscribe
)
```

Examples: a biweekly tier is the same call with `period_secs = 1_209_600`
and `price = 25_000_000` (2.5 Pi) with a 7-day trial (`604_800`).
`price` and `period_secs` are snapshotted onto each subscription at
subscribe time, so later registrations never rewrite existing terms.

## 2. Subscribe (subscriber)

The subscriber calls `subscribe(service_id, auto_renew)` from their
wallet. Confirm the semantics before you build billing around them:

| Case | Pays now | Token approval |
| --- | --- | --- |
| No trial, `auto_renew=true` | 1 period | `approve_periods` periods |
| No trial, `auto_renew=false` | 1 period | 1 period |
| Trial, `auto_renew=true` | No | `approve_periods` periods |
| Trial, `auto_renew=false` | No | None |

Two protections worth designing around (both in the contract, not your
code): a subscriber cannot hold two active subscriptions to the same
service, and a subscriber who already used a trial cannot re-subscribe
trial-only (`auto_renew=false`) — repeat trials require committing to
renewal. You get trial-abuse resistance for free.

## 3. Gate paid features off-chain (read-only)

`is_subscription_active(subscriber, service_id)` needs no auth and is
meant to be called via `simulateTransaction`. A fail-closed gate looks
like this (TypeScript pseudocode against the Stellar SDK RPC client):

```ts
import {
  Contract, TransactionBuilder, rpc, scValToNative, Address,
} from '@stellar/stellar-sdk';

const server = new rpc.Server(RPC_URL);
const contract = new Contract(CONTRACT_ID);

async function isEntitled(subscriberAddress: string, serviceId: bigint): Promise<boolean> {
  try {
    // Source account only supplies sequence/fees for simulation; nothing
    // is signed or submitted on this path.
    const source = await server.getAccount(SOURCE_ADDRESS);
    const op = contract.call(
      'is_subscription_active',
      Address.fromString(subscriberAddress),
      serviceId, // u64
    );
    const tx = new TransactionBuilder(source, {
      fee: '100',
      networkPassphrase: PASSPHRASE,
    }).addOperation(op).setTimeout(0).build();

    const sim = await server.simulateTransaction(tx);
    if ('error' in sim) return false; // fail closed
    return scValToNative(sim.result!.retval) === true;
  } catch {
    return false; // RPC down is not entitlement
  }
}
```

Gate rules that keep this safe:

- Bind the checked address to the authenticated account server-side
  (the wallet that called `subscribe`), never to a client-supplied
  address alone.
- Treat every error, timeout, and malformed reply as **not entitled**.
- A short positive cache (e.g. 60 s) is fine for RPC load; never cache
  non-entitlement denials for long, and never cache "active" beyond a
  few minutes — `service_end_ts` is the source of truth.
- Access is active while `now < service_end_ts` (trials included);
  `cancel` only stops renewal, it does not revoke the current period.

## 4. Charge renewals (merchant, server-side only)

Run `process(service_id, offset, limit)` on a schedule (e.g. hourly)
from your backend. It charges every due auto-renewing subscription via
the pre-approved allowance, page by page:

- **No drift:** `next_charge_ts` advances by `period_secs` from the
  previous charge time, so your cron's exact minute does not matter.
- **Failure isolation:** a failed charge disables that one
  subscription's auto-renewal; the batch continues. Reconcile with
  `get_merchant_subs` (merchant auth) and the `ProcessResult` counts
  (`charged / failed / skipped / total`).
- **Key custody:** `process()` is signed by the merchant. Keep that
  secret server-side only (environment/KMS), never in a client bundle.
  The same split the Pi backend SDK uses: subscribers act from their
  wallets; only charging needs the merchant key.

Subscribers can also self-manage without you: `cancel`,
`toggle_auto_renew`, and `extend_subscription` (refreshes the token
approval on an active subscription).

## 5. Reconcile

Periodically compare three views and alert on disagreement:

1. `get_merchant_subs(merchant, service_id)` — your subscriber list.
2. `is_subscription_active(...)` per subscriber — the gate's view.
3. Ledger payments from subscribers to your merchant wallet — the
   money's view.

If (1) and (3) disagree, trust (3) and investigate; if (2) disagrees
with (1), your cache or clock is wrong, not the contract.

## Notes and limits

- Read (`simulateTransaction`) calls do not bump storage TTLs; mutating
  calls do. Long-lived subscribers are kept warm by normal activity.
- `get_subscription` requires the caller to be the subscriber or the
  service merchant; the gate above deliberately uses the unauthenticated
  `is_subscription_active` instead.
- This example is testnet-oriented. Pin RPC URL, network passphrase,
  and contract ID per network in configuration; never hard-code a
  merchant secret into a repository or a client.
