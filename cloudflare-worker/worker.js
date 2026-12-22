import { handleLicense } from './licenses.mjs';

// Secrets and bindings arrive on `env` per invocation (ES-module format — D1
// bindings are not available to the old service-worker format). bindEnv copies
// them here so the handlers below can keep using plain names.
let ENV;
let RESEND_API_KEY;
let ANALYTICS;

function bindEnv(env) {
  ENV = env;
  RESEND_API_KEY = env.RESEND_API_KEY;
  ANALYTICS = env.ANALYTICS;
}
const FEEDBACK_TO = 'tonictech.inquiry@gmail.com';

const CORS_HEADERS = {
  'Access-Control-Allow-Origin': '*',
  'Access-Control-Allow-Methods': 'GET, POST, OPTIONS',
  'Access-Control-Allow-Headers': 'Content-Type',
};

export default {
  async fetch(request, env) {
    bindEnv(env);
    return handleRequest(request);
  },
  // Weekly report. Cron is configured in wrangler.toml.
  async scheduled(event, env, ctx) {
    bindEnv(env);
    ctx.waitUntil(sendWeeklyReport());
  },
};

async function handleRequest(request) {
  // Handle CORS preflight
  if (request.method === 'OPTIONS') {
    return new Response(null, { status: 204, headers: CORS_HEADERS });
  }

  const url = new URL(request.url);
  const action = url.pathname.slice(1);

  if (action === 'downloads' && request.method === 'GET') {
    return handleDownloads();
  }

  if (request.method !== 'POST') {
    return new Response('Method not allowed', { status: 405, headers: CORS_HEADERS });
  }

  if (!['activate', 'deactivate', 'validate', 'feedback', 'ping'].includes(action)) {
    return new Response('Not found', { status: 404, headers: CORS_HEADERS });
  }

  let body;
  try {
    body = await request.json();
  } catch {
    return json({ error: 'Invalid JSON body' }, 400);
  }

  // Anonymous weekly usage ping. Does not touch LemonSqueezy.
  if (action === 'ping') {
    return handlePing(body);
  }

  // Handle feedback separately — does not touch LemonSqueezy
  if (action === 'feedback') {
    // `machine` matches the instance_name shown against the customer's
    // activation in Lemon Squeezy ("PCNAME [fingerprint]"), so a message can be
    // traced back to an order. Older clients don't send it.
    const machine = typeof body.machine === 'string' ? body.machine : 'unknown';
    const version = typeof body.version === 'string' ? body.version : 'unknown';

    const hasConfig = typeof body.config === 'string' && body.config.length > 0;
    const attachmentName = `config-${safeFilePart(machine)}.json`;
    // From 0.6.9: system info, close-button matching and the recent activity
    // log, sent under the same "Include my setup" consent as the config.
    const hasDiagnostics = typeof body.diagnostics === 'string' && body.diagnostics.length > 0;
    const diagnosticsName = `diagnostics-${safeFilePart(machine)}.txt`;
    const replyEmail = typeof body.reply_email === 'string' ? body.reply_email.trim() : '';

    // Header first, message second. The identifying details are the thing you
    // need before deciding whether to read on, and burying them under a long
    // message means scrolling to find them.
    const text = [
      `Machine:  ${machine}`,
      `Version:  ${version}`,
      `Reply to: ${replyEmail || 'not provided'}`,
      `Config:   ${hasConfig ? `attached as ${attachmentName}` : 'not included'}`,
      `Diagnostics: ${hasDiagnostics ? `attached as ${diagnosticsName}` : 'not included'}`,
      '',
      '────────────────────────────',
      '',
      body.message || '(no message)',
    ].join('\n');

    const payload = {
      from: 'Tonic Tech Feedback <onboarding@resend.dev>',
      to: FEEDBACK_TO,
      subject: `Tonic Tech Feedback — ${machine}`,
      text,
    };

    // Set Reply-To only when the address is plausible. Resend rejects the
    // entire request on a malformed reply_to, and losing the whole message
    // because someone fat-fingered their address would be the worst outcome —
    // the raw text is in the header above either way.
    if (looksLikeEmail(replyEmail)) {
      payload.reply_to = replyEmail;
    }

    // Attached rather than inlined so it can be saved straight to disk and fed
    // back through the app's own config import.
    const attachments = [];
    if (hasConfig) {
      attachments.push({ filename: attachmentName, content: base64Utf8(body.config) });
    }
    if (hasDiagnostics) {
      attachments.push({ filename: diagnosticsName, content: base64Utf8(body.diagnostics) });
    }
    if (attachments.length) payload.attachments = attachments;

    const res = await fetch('https://api.resend.com/emails', {
      method: 'POST',
      headers: {
        'Authorization': `Bearer ${RESEND_API_KEY}`,
        'Content-Type': 'application/json',
      },
      body: JSON.stringify(payload),
    });
    return res.ok ? json({ ok: true }) : json({ error: 'Failed to send feedback' }, 500);
  }

  const result = await handleLicense(action, body, ENV);
  if (result) return json(result.body, result.status);
  if (action === 'validate') {
    // Plain text on purpose. The app keeps the license when the reply isn't
    // JSON, but treats ANY JSON without `valid: true` as revoked and wipes it.
    return new Response('License service unavailable', { status: 503, headers: CORS_HEADERS });
  }
  return json({ error: "Couldn't reach the license service. Please try again in a few minutes." }, 503);
}

// The GitHub call is unauthenticated, so it gets 60 requests/hour per IP — and
// Cloudflare's egress IPs are shared with every other Worker, so that quota is
// often already gone. Calling GitHub per page view made the count vanish at
// random. Cache the total at the edge, and when GitHub refuses, serve the last
// good value instead of an error.
const DL_FRESH_KEY = 'https://cache.internal/downloads/fresh';
const DL_STALE_KEY = 'https://cache.internal/downloads/stale';

async function handleDownloads() {
  const cache = caches.default;
  const fresh = await cache.match(DL_FRESH_KEY);
  if (fresh) return downloadsResponse(await fresh.text());

  const res = await fetch('https://api.github.com/repos/Doogals/AppLauncher/releases', {
    headers: { 'User-Agent': 'tonic-tech-worker' },
  });
  if (!res.ok) {
    const stale = await cache.match(DL_STALE_KEY);
    if (stale) return downloadsResponse(await stale.text());
    return json({ error: 'Failed to fetch' }, 502);
  }
  const releases = await res.json();
  let total = 0;
  for (const release of releases) {
    for (const asset of release.assets) {
      if (asset.name.endsWith('.msi')) total += asset.download_count;
    }
  }
  const body = JSON.stringify({ total });
  await Promise.all([
    cache.put(DL_FRESH_KEY, new Response(body, { headers: { 'Cache-Control': 'public, max-age=600' } })),
    cache.put(DL_STALE_KEY, new Response(body, { headers: { 'Cache-Control': 'public, max-age=2592000' } })),
  ]);
  return downloadsResponse(body);
}

function downloadsResponse(body) {
  return new Response(body, {
    headers: { 'Content-Type': 'application/json', 'Cache-Control': 'public, max-age=300', ...CORS_HEADERS },
  });
}

// ── Usage analytics ─────────────────────────────────────────────────────────

/// The ONLY fields stored. Anything else in the body is discarded.
///
/// This duplicates the allow-list the Rust client already enforces, on purpose:
/// a future client bug cannot start sending something it shouldn't without the
/// Worker being changed too. Two independent gates, not one.
const PING_COUNT_FIELDS = [
  'group_count',
  'item_count',
  'items_by_type',
  'startup_group_count',
  'detached_count',
  'positioned_item_count',
];

function isoWeek(date) {
  // ISO-8601: week 1 is the one containing the first Thursday.
  const d = new Date(Date.UTC(date.getUTCFullYear(), date.getUTCMonth(), date.getUTCDate()));
  d.setUTCDate(d.getUTCDate() + 4 - (d.getUTCDay() || 7));
  const yearStart = new Date(Date.UTC(d.getUTCFullYear(), 0, 1));
  const week = Math.ceil(((d - yearStart) / 86400000 + 1) / 7);
  return `${d.getUTCFullYear()}-W${String(week).padStart(2, '0')}`;
}

function sane(s, max) {
  return typeof s === 'string' && s.length > 0 && s.length <= max ? s : null;
}

async function handlePing(body) {
  const db = ANALYTICS;
  // No database bound yet — accept and drop, so a half-finished deploy never
  // makes the app look broken. The client ignores the response either way.
  if (!db) return json({ ok: true });

  const installId = sane(body.install_id, 64);
  if (!installId) return json({ error: 'bad install_id' }, 400);

  // The week is computed HERE, never taken from the client. A wrong clock on
  // someone's PC must not be able to write into another week's bucket.
  const week = isoWeek(new Date());

  const stats = {};
  for (const key of PING_COUNT_FIELDS) {
    const v = body[key];
    if (typeof v === 'number' && Number.isFinite(v)) stats[key] = v;
    // items_by_type is an object of numbers; copy only numeric members.
    else if (key === 'items_by_type' && v && typeof v === 'object') {
      const out = {};
      for (const [k, n] of Object.entries(v)) {
        if (typeof n === 'number' && Number.isFinite(n)) out[k] = n;
      }
      stats[key] = out;
    }
  }

  try {
    await db
      .prepare(
        `INSERT OR REPLACE INTO pings (install_id, week, version, licensed, os, stats)
         VALUES (?, ?, ?, ?, ?, ?)`
      )
      .bind(
        installId,
        week,
        sane(body.version, 20),
        body.licensed ? 1 : 0,
        sane(body.os, 40),
        JSON.stringify(stats)
      )
      .run();
  } catch {
    // Never surface a storage failure to the app.
    return json({ ok: true });
  }

  return json({ ok: true });
}

async function sendWeeklyReport() {
  const db = ANALYTICS;
  if (!db) return;

  // Report on the week that just ENDED. The cron fires Monday, so "now" is
  // already in the new week.
  const lastWeek = isoWeek(new Date(Date.now() - 3 * 86400000));
  const weekBefore = isoWeek(new Date(Date.now() - 10 * 86400000));

  const rows = (await db.prepare('SELECT * FROM pings WHERE week = ?').bind(lastWeek).all()).results || [];
  const prevCount =
    (await db.prepare('SELECT COUNT(*) AS n FROM pings WHERE week = ?').bind(weekBefore).first())?.n ?? 0;

  const total = rows.length;
  const licensed = rows.filter(r => r.licensed === 1).length;

  const byVersion = {};
  for (const r of rows) byVersion[r.version || 'unknown'] = (byVersion[r.version || 'unknown'] || 0) + 1;
  const versionLine = Object.entries(byVersion)
    .sort((a, b) => b[1] - a[1])
    .map(([v, n]) => `${v}: ${n}`)
    .join('    ') || '(none)';

  const stats = rows.map(r => { try { return JSON.parse(r.stats); } catch { return {}; } });
  const median = key => {
    const xs = stats.map(s => s[key]).filter(n => typeof n === 'number').sort((a, b) => a - b);
    return xs.length ? xs[Math.floor(xs.length / 2)] : 0;
  };
  const countWhere = pred => stats.filter(pred).length;
  const pct = (n, d) => (d ? ` (${Math.round((n / d) * 100)}%)` : '');

  const usingStartup = countWhere(s => (s.startup_group_count || 0) > 0);
  const usingDetached = countWhere(s => (s.detached_count || 0) > 0);
  const usingPlacement = countWhere(s => (s.positioned_item_count || 0) > 0);

  const delta = total - prevCount;
  const deltaStr = prevCount ? `  (${delta >= 0 ? '+' : ''}${delta} vs previous week)` : '';

  const text = [
    `TakeOff — ${lastWeek}`,
    '',
    `Active installs:  ${total}${deltaStr}`,
    `  Licensed:       ${licensed}`,
    `  Free:           ${total - licensed}`,
    '',
    `Versions:  ${versionLine}`,
    '',
    `Median groups per install:  ${median('group_count')}`,
    `Median items per install:   ${median('item_count')}`,
    '',
    `Using startup groups:   ${usingStartup}${pct(usingStartup, licensed)} of licensed`,
    `Using saved placement:  ${usingPlacement}${pct(usingPlacement, total)}`,
    `Detached a group:       ${usingDetached}${pct(usingDetached, total)}`,
  ].join('\n');

  await fetch('https://api.resend.com/emails', {
    method: 'POST',
    headers: {
      'Authorization': `Bearer ${RESEND_API_KEY}`,
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({
      from: 'TakeOff Analytics <onboarding@resend.dev>',
      to: FEEDBACK_TO,
      subject: `TakeOff weekly — ${total} active`,
      text,
    }),
  });

  // Retention: per-install rows older than ~26 weeks serve no question being
  // asked, and keeping them would be hard to defend.
  const cutoff = isoWeek(new Date(Date.now() - 26 * 7 * 86400000));
  try {
    await db.prepare('DELETE FROM pings WHERE week < ?').bind(cutoff).run();
  } catch { /* pruning is best-effort */ }
}

function json(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { 'Content-Type': 'application/json', ...CORS_HEADERS },
  });
}

// btoa() throws on any code point above U+00FF, and group names and file paths
// routinely contain accented characters and emoji. Encode to UTF-8 bytes first.
function base64Utf8(str) {
  const bytes = new TextEncoder().encode(str);
  let binary = '';
  // Chunked because String.fromCharCode(...bytes) blows the argument limit on
  // anything larger than a few tens of kilobytes.
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + CHUNK));
  }
  return btoa(binary);
}

// Loose sanity check, not RFC validation. The only job here is to avoid handing
// Resend something it will reject outright; anything that gets past this and is
// still wrong just bounces when you hit Reply, which is recoverable.
function looksLikeEmail(s) {
  return typeof s === 'string'
    && s.length > 2
    && s.length <= 254
    && /^[^\s@,;<>]+@[^\s@,;<>]+\.[^\s@,;<>]+$/.test(s);
}

// The machine label is user-influenced (it embeds COMPUTERNAME), so it is not
// trusted directly in a filename.
function safeFilePart(s) {
  return (s || 'unknown').replace(/[^a-zA-Z0-9._-]+/g, '-').slice(0, 60) || 'unknown';
}
