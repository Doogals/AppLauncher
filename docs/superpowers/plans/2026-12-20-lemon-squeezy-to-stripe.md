# Leaving Lemon Squeezy: move to Stripe Managed Payments

Paused by Doug on 2026-12-20; he will say when to start. **Lemon Squeezy stops
everything, renewals included, on 31 March 2027**, with no extensions, and says to
start by mid-January. Sources: docs.lemonsqueezy.com/migration (guide, FAQ,
digital-fulfillment), docs.stripe.com/payments/managed-payments, stripe.com/pricing.

## Why Stripe

Doug's choice over Polar, which would have hosted the license keys but has
complaints about closed accounts and held payouts. Managed Payments stays the
merchant of record, so sales tax and VAT are Stripe's job. No monthly fee:
3.5% + 2.9% + 30¢ + 0.7% on subscriptions, about 66¢ of $5 (US card); the 3.5%
is 1.5% until 1 Dec 2027 for sellers who move. No PayPal.

What it lacks is license keys, so **we become the license server**. If ours fails,
someone can pay and get no key: that is the risk to design against.

## Why customers notice nothing

Installed copies talk only to our Worker, never to Lemon Squeezy. Keep the replies
of `/activate`, `/deactivate`, `/validate` exactly as they are, and import every key
and activation ID unchanged.

Do first, independent of Stripe: deploy `cloudflare-worker/licenses.mjs`. Today any
JSON error from Lemon Squeezy (outage, rate limit, shutdown) reaches the app as
`valid: false`, and the app wipes the license. Written and tested, NOT deployed.

## What to build (all on the existing Worker)

- **D1 tables**: licenses (key, email, status, activation limit, Stripe customer and
  subscription IDs, source `lemonsqueezy`|`stripe`), activations (id, key, label),
  handled webhook event IDs. Separate from the analytics table: usage data must
  never be joinable to a purchase.
- **Import** from the Lemon Squeezy API, safe to re-run: keys, limits, status,
  instances. An instance's `identifier` is the `instance_id` the app saved.
- **Stripe webhook**, signature checked, each event handled once:
  - `checkout.session.completed` (paid): create a key, email it through Resend.
  - `customer.subscription.updated` / `.deleted`: follow the subscription. One failed
    payment is not an end; a cancellation runs to the end of the paid period.
  - Full refund or dispute: disable the key.
- **Lemon Squeezy webhook** `subscription_migrated`: keep the key, switch its source
  to `stripe`. The old subscription then shows as expired; that is NOT a cancellation.
- **Validate** from D1 first, falling back to Lemon Squeezy for anything not imported.
- **Safety net**: thanks.html shows the key as well as emailing it; a "resend my
  key" form that only ever emails the address on file; an email to Doug when a paid
  checkout has no key after a few minutes.
- Same-PC reclaim carries over: match on `COMPUTERNAME [8 hex]`.

## Steps (D = Doug, C = Claude)

1. C: deploy the lockout fix (with Doug's OK).
2. D: create the Stripe account from the Migration Hub in the Lemon Squeezy
   dashboard, and pass the Managed Payments eligibility review. C cannot do this.
3. C: build the above and test it in the Stripe sandbox. D enters every secret
   through `wrangler secret put`; none go in chat.
4. C: import live keys; check a real key activates, validates and deactivates.
5. C: `tonic-tech.com/buy` redirect to the Stripe payment link. Point the site,
   README and app (`config.js` STORE_URL, `lib.rs`) at it, so another move never
   needs an app update. Update thanks.html, privacy.html, uet.js. Release the app.
6. D+C: one real purchase end to end, then refund it. New sales now go to Stripe.
7. D: migrate subscriptions in the Toolkit. Customers get 14 days' notice and can
   opt out. PayPal subscribers must buy again. Starting this permanently closes
   Lemon Squeezy to new orders made through its API.
8. D: point the old Lemon Squeezy checkout links at Stripe (their "share links"),
   which keeps the Buy button in older TakeOff versions working for as long as
   Lemon Squeezy serves those links.
9. D: download tax documents and order history before 31 March.
10. C: remove the Lemon Squeezy code and secret.

Leave at least 14 days' notice plus a week of slack: start step 7 by 1 March 2027.
