import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { listAll } from './permission-lists.js';
import { setActionsStore, setWalletsStore } from './auth.js';
import { buildActionsMultiSelect, buildWalletMultiSelect, preSelectMultiSelect, getSelectedStringValues } from './groups.js';

function actionClient(count) {
  const rows = Array.from({ length: count }, (_, i) => ({ id: String(i + 1), name: 'Action ' + (i + 1) }));
  const calls = [];
  return {
    rows, calls,
    async listActions(options) {
      calls.push(options);
      const start = Number(options.pageNumber) * Number(options.pageSize);
      return rows.slice(start, start + Number(options.pageSize));
    },
  };
}

test('action 21 is available in the group picker without removing earlier actions', async () => {
  const client = actionClient(21);
  const items = await listAll(client, 'listActions', { apiKey: 'test' });
  assert.deepEqual(items, client.rows);
  assert.deepEqual(client.calls, ['0', '1'].map(pageNumber => ({ apiKey: 'test', pageNumber, pageSize: '20' })));
  setActionsStore(items);
  const html = buildActionsMultiSelect('picker', false);
  assert.match(html, /value="21"><span>Action 21</);
  assert.equal((html.match(/type="checkbox"/g) || []).length, 22); // Includes All.
});

for (const count of [0, 19, 20, 40, 43]) {
  test('group prefill reads all ' + count + ' actions and keeps the group filter', async () => {
    const client = actionClient(count);
    const options = { apiKey: 'test', groupId: '42' };
    assert.deepEqual(await listAll(client, 'listActions', options), client.rows);
    assert.equal(client.calls.length, Math.floor(count / 20) + 1);
    client.calls.forEach((call, page) => {
      assert.deepEqual(call, { ...options, pageNumber: String(page), pageSize: '20' });
    });
  });
}

test('a later page failure never returns partial permissions', async () => {
  const client = actionClient(21);
  await assert.rejects(listAll({
    async listActions(options) {
      if (options.pageNumber === '1') throw new Error('page unavailable');
      return client.listActions(options);
    },
  }, 'listActions', { apiKey: 'test', groupId: '1' }), /page unavailable/);
});

test('a stale response is discarded before another page is requested', async () => {
  const client = actionClient(41);
  const result = await listAll(client, 'listActions', { apiKey: 'test' }, () => client.calls.length === 0);
  assert.equal(result, undefined);
  assert.equal(client.calls.length, 1);
});

test('wallet 21 is both available and returned in the saved group permissions', async () => {
  const rows = Array.from({ length: 21 }, (_, i) => ({ id: '0', wallet_address: 'wallet' + (i + 1) }));
  const page = ({ pageNumber }) => rows.slice(20 * pageNumber, 20 * pageNumber + 20);
  const client = { listWallets: page, listWalletsInGroup: page };
  setWalletsStore(await listAll(client, 'listWallets', { apiKey: 'test' }));
  assert.match(buildWalletMultiSelect('picker', false), /value="wallet21"/);
  assert.deepEqual(await listAll(client, 'listWalletsInGroup', { apiKey: 'test', groupId: '1' }), rows);
});

test('an overlapping page fails instead of looping or publishing a partial list', async () => {
  const rows = actionClient(20).rows;
  await assert.rejects(listAll({
    listActions({ pageNumber }) {
      assert.ok(Number(pageNumber) < 2);
      return rows;
    },
  }, 'listActions', {}), /Inconsistent/);
});

test('saved grants absent from the account list survive a round trip alongside wildcard options', (t) => {
  const original = globalThis.document;
  t.after(() => {
    if (original === undefined) delete globalThis.document;
    else globalThis.document = original;
  });
  for (const wildcard of ['0', '0x0000000000000000000000000000000000000000']) {
    const boxes = [{ value: wildcard, nextElementSibling: { textContent: 'All' } }];
    const wrap = {
      id: 'picker', isConnected: true, dataset: {},
      querySelectorAll: (selector) => selector.endsWith(':checked') ? boxes.filter(b => b.checked) : boxes,
      querySelector: () => ({ appendChild(label) { boxes.push(label.input); } }),
    };
    globalThis.document = {
      getElementById: () => wrap,
      createElement: () => ({ append(input, text) { this.input = input; input.nextElementSibling = text; } }),
    };
    preSelectMultiSelect(wrap, [wildcard, 'unlisted']);
    assert.deepEqual(getSelectedStringValues('picker'), [wildcard, 'unlisted']);
    assert.equal(boxes[1].nextElementSibling.textContent, 'unlisted (not listed)');
  }
});

test('a superseded account load cannot overwrite newer data, and failed reloads stay failed', async () => {
  const source = readFileSync(new URL('./permission-lists.js', import.meta.url), 'utf8')
    .replace(/^import .*;$/gm, '').replace(/^export /gm, '');
  const noop = () => {};
  let client = actionClient(21);
  const context = {
    document: { getElementById: () => null }, getClient: () => client,
    isAuthenticated: () => true, getEffectiveApiKey: () => 'test', getListSession: () => 'session',
    LIST_PAGE_SIZE: '20', hideStatus: noop, showStatus: noop, setStat: noop,
    updateStatCards: noop, logError: noop, formatError: String,
  };
  vm.runInNewContext(source, context);
  const published = [];
  const list = context.createAccountList('actions', 'listActions', rows => published.push(rows.length), noop);
  const first = list.load();
  assert.equal(list.getState(), 'loading');
  client = actionClient(2);
  await Promise.all([first, list.load()]);
  assert.equal(list.getState(), 'ready');
  client = { listActions: () => { throw new Error('offline'); } };
  await list.load();
  assert.equal(list.getState(), 'failed');
  assert.deepEqual(published, [2]);
});
