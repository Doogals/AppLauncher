// node --test cloudflare-worker/
import test from 'node:test';
import assert from 'node:assert/strict';
import { handleLicense } from './licenses.mjs';

const ENV = { LS_API_KEY: 'x' };
const V = { license_key: 'K', instance_id: 'I' };
const A = { license_key: 'K', instance_name: 'PC [aa]' };
const json = (status, data) => () => new Response(JSON.stringify(data), { status });
const down = () => { throw new Error('network'); };

// routes: [url substring, reply] — each used once, in order, so calls are checked too.
function fake(...routes) {
  const f = async (url) => {
    const [want, reply] = routes.shift() || assert.fail('unexpected call ' + url);
    assert.ok(url.includes(want), `${url} should include ${want}`);
    return reply();
  };
  f.done = () => assert.equal(routes.length, 0, 'calls left over');
  return f;
}
const run = async (action, body, env, ...routes) => {
  const f = fake(...routes);
  const r = await handleLicense(action, body, env, f);
  f.done();
  return r;
};
const valid = r => r?.body.valid;

test('real answers pass through', async () => {
  assert.equal(valid(await run('validate', V, ENV, ['lemon', json(200, { valid: true })])), true);
  assert.equal(valid(await run('validate', V, ENV, ['lemon', json(404, { valid: false, error: 'license_key not found.' })])), false);
  assert.equal(valid(await run('validate', V, ENV, ['lemon', json(200, { valid: false })])), false);
});

test('an outage is never reported as an invalid license', async () => {
  for (const reply of [down, json(500, { valid: false }), json(429, { message: 'slow down' }),
    json(410, { errors: [{ detail: 'Gone' }] }), json(404, { message: 'no route' }),
    () => new Response('<h1>Goodbye</h1>', { status: 200 })]) {
    assert.equal(await run('validate', V, ENV, ['lemon', reply]), null);
  }
});

test('activate and deactivate keep the shape the app expects', async () => {
  assert.deepEqual((await run('activate', A, ENV, ['lemon', json(200, { activated: true, instance: { id: 'i', name: 'n' } })])).body,
    { instance_id: 'i', instance_name: 'n' });
  assert.deepEqual((await run('deactivate', V, ENV, ['lemon', json(200, { deactivated: true })])).body, { ok: true });
});

test('a full key is freed only for the same PC', async () => {
  const full = json(400, { activated: false, error: 'This license key has reached the activation limit.', license_key: { id: 7 } });
  const insts = name => json(200, { data: [{ attributes: { name, identifier: 'u' } }] });
  assert.equal((await run('activate', A, ENV, ['activate', full], ['instances', insts('PC [aa]')],
    ['deactivate', json(200, { deactivated: true })],
    ['activate', json(200, { activated: true, instance: { id: 'i2', name: 'PC [aa]' } })])).body.instance_id, 'i2');
  assert.match((await run('activate', A, ENV, ['activate', full], ['instances', insts('OTHER [bb]')])).body.error, /limit/);
});
