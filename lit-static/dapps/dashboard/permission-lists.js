// The account tables and the group editor must use complete lists.
import { getEffectiveApiKey, isAuthenticated, getClient, getListSession, setStat, updateStatCards, LIST_PAGE_SIZE } from './auth.js';
import { hideStatus, showStatus, logError, formatError } from './ui-utils.js';

export async function listAll(client, method, options, isCurrent = () => true) {
  const items = [];
  const seen = new Set();
  for (let page = 0; isCurrent(); page++) {
    const rows = await client[method]({ ...options, pageNumber: String(page), pageSize: LIST_PAGE_SIZE });
    if (!isCurrent()) return;
    for (const row of rows) {
      const key = row.wallet_address ?? row.id;
      // Repeated pages or overlapping offsets cannot be trusted for a replacement write.
      if (key == null || seen.has(key)) throw new Error('Inconsistent permission list. Please reload.');
      seen.add(key);
      items.push(row);
    }
    if (rows.length < Number(LIST_PAGE_SIZE)) return items;
  }
}

export function createAccountList(name, method, setStore, render) {
  let version = 0;
  let state = 'idle';
  async function load() {
    if (!isAuthenticated()) return;
    const request = ++version;
    const session = getListSession();
    const isCurrent = () => request === version && isAuthenticated() && session === getListSession();
    const apiKey = getEffectiveApiKey();
    state = 'loading';
    hideStatus(name + '-status');
    const btn = document.getElementById('btn-load-' + name);
    if (btn) btn.disabled = true;
    try {
      const items = await listAll(await getClient(), method, { apiKey }, isCurrent);
      if (!items || !isCurrent()) return;
      setStore(items);
      render(items);
      setStat(name, items.length);
      updateStatCards();
      state = 'ready';
      return items;
    } catch (e) {
      if (!isCurrent()) return;
      logError(method, e);
      showStatus(name + '-status', 'Error: ' + formatError(e), 'error');
    } finally {
      if (request === version) {
        if (state === 'loading') state = 'failed';
        if (btn) btn.disabled = false;
      }
    }
  }
  return { load, getState: () => state };
}
