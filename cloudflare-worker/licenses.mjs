// License actions: activate, deactivate, validate.
//
// Lemon Squeezy shuts down 31 March 2027. The replacement (our own keys in D1,
// paid for through Stripe) is planned in
// docs/superpowers/plans/2026-12-20-lemon-squeezy-to-stripe.md.
//
// THE RULE: only a clear "no" from a license service may come back as
// `valid: false`. The app reacts to that by wiping the customer's license, so an
// outage, a rate limit or a shut-down API must never look like one.
// Every function returns { status, body }, or null for "couldn't find out".

const LS = 'https://api.lemonsqueezy.com/v1';

async function call(fetchFn, url, options) {
  try {
    const res = await fetchFn(url, options);
    const data = await res.json();
    if (res.status === 429 || res.status >= 500 || !data || typeof data !== 'object') return null;
    return { status: res.status, ok: res.ok, data };
  } catch {
    return null; // unreachable, or not JSON
  }
}

const lemonPost = (action, payload, env) => [
  `${LS}/licenses/${action}`,
  {
    method: 'POST',
    headers: {
      'Authorization': `Bearer ${env.LS_API_KEY}`,
      'Content-Type': 'application/json',
      'Accept': 'application/json',
    },
    body: JSON.stringify(payload),
  },
];

export async function handleLicense(action, body, env, fetchFn = fetch) {
  let r = await call(fetchFn, ...lemonPost(action, body, env));
  if (!r) return null;

  if (action === 'validate') {
    // Its real answers always carry a true/false `valid`, even the 404 for an
    // unknown key. Anything else is not an answer about this key.
    if (typeof r.data.valid !== 'boolean') return null;
    return { status: 200, body: { valid: r.ok && r.data.valid } };
  }
  if (action === 'deactivate') {
    return r.ok && r.data.deactivated ? { status: 200, body: { ok: true } }
      : { status: 400, body: { error: r.data.error || 'Deactivation failed' } };
  }
  let reclaimed = 0;
  if (!r.data.activated && /activation limit/i.test(String(r.data.error || ''))) {
    reclaimed = await freeSameMachineOnLemon(body, r.data, env, fetchFn);
    if (reclaimed) r = await call(fetchFn, ...lemonPost(action, body, env)) || r;
  }
  if (r.ok && r.data.activated) {
    return { status: 200, body: {
      instance_id: r.data.instance.id, instance_name: r.data.instance.name,
      ...(reclaimed && { reclaimed }),
    } };
  }
  return { status: 400, body: { error: r.data.error || r.data.errors?.[0]?.detail || 'Activation failed' } };
}

// Self-healing reactivation. Every activation makes a NEW instance, so someone
// who reinstalls Windows or loses their config burns one for good, and is
// eventually locked out of a key they pay for. When a key is out of activations,
// free any registered under the SAME instance_name (computer name + machine
// fingerprint). A genuinely different PC never matches, so it stays blocked.
// Any failure frees nothing, and the customer sees the original error.
async function freeSameMachineOnLemon(body, failed, env, fetchFn) {
  const keyId = failed.license_key?.id;
  if (!keyId || !body.instance_name) return 0;
  const list = await call(fetchFn,
    `${LS}/license-key-instances?filter[license_key_id]=${encodeURIComponent(keyId)}&page[size]=100`,
    { headers: { 'Authorization': `Bearer ${env.LS_API_KEY}`, 'Accept': 'application/vnd.api+json' } });
  if (!list?.ok || !Array.isArray(list.data.data)) return 0;
  let freed = 0;
  for (const inst of list.data.data) {
    // `identifier` is the UUID /deactivate expects, NOT the numeric resource id.
    const id = inst?.attributes?.identifier;
    if (!id || inst.attributes.name !== body.instance_name) continue;
    const r = await call(fetchFn, ...lemonPost('deactivate', { license_key: body.license_key, instance_id: id }, env));
    if (r?.ok && r.data.deactivated) freed++;
  }
  return freed;
}
