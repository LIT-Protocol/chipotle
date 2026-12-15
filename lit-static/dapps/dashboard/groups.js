/**
 * Groups — CRUD, table rendering, multi-select builders.
 */

import { getEffectiveApiKey, isAuthenticated, getClient, getGroupsStore, setGroupsStore, getWalletsStore, getActionsStore, setStat, updateStatCards, LIST_PAGE_SIZE, getListSession } from './auth.js';
import { escapeHtml, showStatus, hideStatus, showActionProgress, closeActionProgress, openModal, closeModal, confirmDelete, formatError, logError, ICON_PENCIL, ICON_TRASH, warnBadge } from './ui-utils.js';

import { getActionsState, loadActions } from './actions.js';
import { getWalletsState, loadWallets } from './wallets.js';
import { listAll } from './permission-lists.js';
import { populateWildcardWarnings } from './wildcard-warnings.js';

// ----- Multi-select builders -----

export function buildMultiSelect(id, items, getValue, getLabel, placeholder, disabled) {
  const d = disabled ? ' disabled' : '';
  let opts = items.map((item) =>
    '<label class="ms-option"><input type="checkbox" value="' + escapeHtml(String(getValue(item))) + '"' + d + '><span>' + escapeHtml(getLabel(item)) + '</span></label>'
  ).join('');
  if (!opts) opts = '<div class="ms-option" style="opacity:0.6;cursor:default;">No items available</div>';
  return (
    '<div class="ms-wrap" id="' + id + '" data-placeholder="' + escapeHtml(placeholder) + '">' +
      '<button type="button" class="ms-trigger"' + (disabled ? ' disabled' : '') + '>' +
        '<span class="ms-summary">' + escapeHtml(placeholder) + '</span>' +
        '<span class="ms-arrow" aria-hidden="true"></span>' +
      '</button>' +
      '<div class="ms-dropdown">' + opts + '</div>' +
    '</div>'
  );
}

// Canonical decimal form of a group id. list_groups returns ids as 0x-padded
// 32-byte hex in API mode but as decimal in sovereign mode, while usage-key
// permission arrays (can_execute_in_groups, \u2026) are always plain integers. Use
// decimal everywhere so the multi-select checkbox value matches both the saved
// permission ids (for pre-fill) and getSelectedGroupIds()'s Number() read.
export function normalizeGroupId(id) {
  try {
    return BigInt(id).toString();
  } catch {
    return String(id);
  }
}

export function buildGroupMultiSelect(id, disabled, { allowAll = false, selectedIds = [] } = {}) {
  const items = getGroupsStore().filter((g) => normalizeGroupId(g.id) !== '0');
  if (allowAll) items.unshift({ id: '0', name: 'All Groups' });
  // Preserve saved grants that aren't in the loaded page, including legacy 0.
  // Editing a name must not silently revoke permissions.
  const listed = new Set(items.map((g) => normalizeGroupId(g.id)));
  for (const value of selectedIds) {
    const groupId = normalizeGroupId(value);
    if (!listed.has(groupId)) {
      items.push({ id: groupId, name: groupId === '0' ? '0 (no management access)' : `Group ${groupId} (not listed)` });
      listed.add(groupId);
    }
  }
  return buildMultiSelect(id, items, (g) => normalizeGroupId(g.id), (g) => g.name || String(g.id), 'Select groups\u2026', disabled);
}

export function buildWalletMultiSelect(id, disabled) {
  const items = [{ wallet_address: '0x0000000000000000000000000000000000000000', name: 'All' }, ...getWalletsStore()];
  return buildMultiSelect(id, items, (w) => w.wallet_address, (w) => w.name || w.wallet_address, 'Select PKPs\u2026', disabled);
}

export function buildActionsMultiSelect(id, disabled) {
  const items = [{ id: '0', name: 'All' }, ...getActionsStore()];
  return buildMultiSelect(id, items, (a) => a.id, (a) => a.name || a.id, 'Select actions\u2026', disabled);
}

export function updateMultiSelectSummary(id) {
  const wrap = document.getElementById(id);
  if (!wrap) return;
  const summaryEl = wrap.querySelector('.ms-summary');
  const checked = [...wrap.querySelectorAll('input[type="checkbox"]:checked')];
  const placeholder = wrap.dataset.placeholder || 'Select\u2026';
  summaryEl.textContent = checked.length === 0
    ? placeholder
    : checked.map((c) => c.nextElementSibling.textContent).join(', ');
}

// Open a multi-select dropdown and start listening for outside clicks. The
// document listener lives only while the dropdown is open (see closeMultiSelect),
// so closing the modal never leaves orphan listeners accumulating on document.
function openMultiSelect(wrap) {
  wrap.classList.add('is-open');
  if (wrap._msOutside) return;
  const onOutside = (e) => { if (!wrap.contains(e.target)) closeMultiSelect(wrap); };
  wrap._msOutside = onOutside;
  document.addEventListener('click', onOutside);
}

function closeMultiSelect(wrap) {
  wrap.classList.remove('is-open');
  if (wrap._msOutside) {
    document.removeEventListener('click', wrap._msOutside);
    wrap._msOutside = null;
  }
}

export function attachGroupMultiSelectLogic(id, allowAll = true) {
  const wrap = document.getElementById(id);
  if (!wrap) return;
  const trigger = wrap.querySelector('.ms-trigger');
  const allCb = allowAll ? wrap.querySelector('input[value="0"]') ||
    wrap.querySelector('input[value="0x0000000000000000000000000000000000000000"]') : null;

  trigger.addEventListener('click', (e) => {
    e.preventDefault();
    if (wrap.classList.contains('is-open')) { closeMultiSelect(wrap); return; }
    document.querySelectorAll('.ms-wrap.is-open').forEach((w) => { if (w !== wrap) closeMultiSelect(w); });
    openMultiSelect(wrap);
  });

  wrap.querySelectorAll('input[type="checkbox"]').forEach((cb) => {
    cb.addEventListener('change', () => {
      if (cb === allCb && allCb.checked) {
        wrap.querySelectorAll('input[type="checkbox"]').forEach((c) => { if (c !== allCb) c.checked = false; });
      } else if (cb !== allCb && cb.checked && allCb && allCb.checked) {
        allCb.checked = false;
      }
      updateMultiSelectSummary(id);
    });
  });
}

export function getSelectedGroupIds(id) {
  const wrap = document.getElementById(id);
  if (!wrap) return [];
  return [...wrap.querySelectorAll('input[type="checkbox"]:checked')].map((c) => Number(c.value));
}

export function getSelectedStringValues(id) {
  const wrap = document.getElementById(id);
  if (!wrap) return [];
  return [...wrap.querySelectorAll('input[type="checkbox"]:checked')].map((c) => c.value);
}

function selectAllInMultiSelect(id) {
  const wrap = document.getElementById(id);
  if (!wrap) return;
  const allCb = wrap.querySelector('input[value="0"]') || wrap.querySelector('input[value="0x0000000000000000000000000000000000000000"]');
  wrap.querySelectorAll('input[type="checkbox"]').forEach((cb) => { cb.checked = cb === allCb; });
  updateMultiSelectSummary(id);
}

// ----- Table rendering -----

let groupRenderVersion = 0;

export function renderGroupsTable(items) {
  const version = ++groupRenderVersion;
  const tbody = document.getElementById('groups-tbody');
  const empty = document.getElementById('groups-empty');
  if (!tbody) return;
  tbody.innerHTML = '';
  if (!items || items.length === 0) {
    if (empty) empty.style.display = 'block';
    return;
  }
  if (empty) empty.style.display = 'none';
  const rows = [];
  items.forEach((item) => {
    const tr = document.createElement('tr');
    tr.innerHTML =
      '<td><strong>' + escapeHtml(item.name || '') + '</strong>' +
        '<span class="warn-slot"></span></td>' +
      '<td class="mono">' + escapeHtml(item.description || '') + '</td>' +
      '<td class="cell-actions"></td>';
    const actionsCell = tr.querySelector('.cell-actions');
    const editBtn = document.createElement('button');
    editBtn.type = 'button';
    editBtn.className = 'btn-icon';
    editBtn.title = 'Edit';
    editBtn.innerHTML = ICON_PENCIL;
    editBtn.addEventListener('click', () => openEditGroupModal(item));
    actionsCell.appendChild(editBtn);
    const delBtn = document.createElement('button');
    delBtn.type = 'button';
    delBtn.className = 'btn-icon btn-icon-danger';
    delBtn.title = 'Delete';
    delBtn.innerHTML = ICON_TRASH;
    delBtn.addEventListener('click', () => confirmAndRemoveGroup(item));
    actionsCell.appendChild(delBtn);
    tbody.appendChild(tr);
    rows.push({ groupId: normalizeGroupId(item.id), slot: tr.querySelector('.warn-slot') });
  });
  if (!isAuthenticated()) return;
  const session = getListSession();
  const apiKey = getEffectiveApiKey();
  const isCurrent = () => version === groupRenderVersion && isAuthenticated() && session === getListSession();
  void populateWildcardWarnings({
    rows, getClient, apiKey, pageSize: Number(LIST_PAGE_SIZE), isCurrent,
    onWarning: ({ slot }) => {
      if (slot.isConnected) slot.innerHTML = warnBadge(
        'This group permits All PKPs (wildcard), including PKPs scoped more narrowly in other groups. Action restrictions still apply.');
    },
    onError: (error) => logError('groupPkpWildcard:list', error),
  });
}

// ----- Load -----

export async function loadGroups() {
  const version = ++groupRenderVersion;
  const session = getListSession();
  const apiKey = getEffectiveApiKey();
  if (!isAuthenticated()) return;
  hideStatus('groups-status');
  const btn = document.getElementById('btn-load-groups');
  if (btn) btn.disabled = true;
  try {
    const client = await getClient();
    const items = await client.listGroups({ apiKey, pageNumber: '0', pageSize: LIST_PAGE_SIZE });
    if (version !== groupRenderVersion || session !== getListSession() || !isAuthenticated()) return [];
    setGroupsStore(items);
    renderGroupsTable(items);
    setStat('groups', items.length);
    updateStatCards();
    return items;
  } catch (e) {
    logError('loadGroups', e);
    showStatus('groups-status', 'Error: ' + formatError(e), 'error');
    return [];
  } finally {
    if (btn) btn.disabled = false;
  }
}

// ----- CRUD -----

async function confirmAndRemoveGroup(item) {
  const label = item.name || item.id || '—';
  const msg = 'Delete group "' + label + '"? This cannot be undone.';
  const confirmed = await confirmDelete(msg);
  if (!confirmed) return;
  const apiKey = getEffectiveApiKey();
  if (!isAuthenticated()) return;
  hideStatus('groups-status');
  try {
    showActionProgress('Deleting group', `Deleting group "${escapeHtml(label)}".`);
    const client = await getClient();
    await client.removeGroup({ apiKey, groupId: item.id });
    setGroupsStore(getGroupsStore().filter((g) => g.id !== item.id));
    renderGroupsTable(getGroupsStore());
    updateStatCards();
    showStatus('groups-status', 'Group deleted.', 'success');
  } catch (e) {
    logError('removeGroup', e);
    showStatus('groups-status', 'Error: ' + formatError(e), 'error');
  } finally {
    closeActionProgress();
  }
}

// Re-check the boxes in a multi-select that match `values`. `wrap` is the
// captured .ms-wrap node (not an id) so a stale async caller can verify the
// modal wasn't closed/rebuilt out from under it via wrap.isConnected.
export function preSelectMultiSelect(wrap, values) {
  if (!wrap || !wrap.isConnected || !values || !values.length) return;
  const valSet = new Set(values.map(String));
  wrap.querySelectorAll('input[type="checkbox"]').forEach((cb) => {
    if (valSet.delete(cb.value)) cb.checked = true;
  });
  // Group grants can exist independently of account metadata. Preserve the
  // returned identifiers even when the account has no corresponding option.
  for (const value of valSet) {
    const label = document.createElement('label');
    label.className = 'ms-option';
    const input = document.createElement('input');
    input.type = 'checkbox';
    input.value = value;
    input.checked = true;
    const text = document.createElement('span');
    text.textContent = value + ' (not listed)';
    label.append(input, text);
    wrap.querySelector('.ms-dropdown').appendChild(label);
  }
  updateMultiSelectSummary(wrap.id);
}

// listGroups returns only {id, name, description}, so the group's currently
// permitted PKPs and actions have to be fetched per-group to pre-fill the
// edit modal's multi-selects.
// The server maps the U256::ZERO "any/all" sentinel to the string id "n/a"
// (metadata_to_item), but the modal's "All" option uses checkbox value "0".
const WILDCARD_ITEM_ID = 'n/a';

async function preselectGroupPermissions(item) {
  const apiKey = getEffectiveApiKey();
  // normalizeGroupId, not Number(): API-mode ids are 0x-padded hex and large
  // u256 values would lose precision (or become NaN) through JS Number.
  const groupId = normalizeGroupId(item.id);
  const pkpWrap = document.getElementById('modal-group-pkp-ids');
  const cidWrap = document.getElementById('modal-group-cid-hashes');
  const session = getListSession();
  const isCurrent = () => cidWrap.isConnected && isAuthenticated() && session === getListSession();
  const client = await getClient();
  const [wallets, actions] = await Promise.all([
    listAll(client, 'listWalletsInGroup', { apiKey, groupId }, isCurrent),
    listAll(client, 'listActions', { apiKey, groupId }, isCurrent),
  ]);
  if (!isCurrent()) return false;
  preSelectMultiSelect(pkpWrap, wallets.map((w) => w.wallet_address));
  preSelectMultiSelect(cidWrap, actions.map((a) => a.id === WILDCARD_ITEM_ID ? '0' : a.id));
  return true;
}

function openGroupModal(item = null) {
  if (getActionsState() === 'idle') void loadActions();
  if (getWalletsState() === 'idle') void loadWallets();
  const states = [getActionsState(), getWalletsState()];
  if (!states.every((state) => state === 'ready')) {
    const message = states.includes('failed')
      ? 'Could not load all actions and wallets. Reload the failed list before editing groups.'
      : 'Actions and wallets are still loading. Try again in a moment.';
    showStatus('groups-status', message, 'error');
    return;
  }
  const session = getListSession();
  hideStatus('groups-status');
  const isEdit = item != null;
  const nameId = isEdit ? 'modal-edit-group-name' : 'modal-group-name';
  const descId = isEdit ? 'modal-edit-group-desc' : 'modal-group-desc';

  const overlay = document.getElementById('modal-overlay');
  const titleEl = document.getElementById('modal-title');
  const modalBody = document.getElementById('modal-body');
  const modalFooter = document.getElementById('modal-footer');
  if (!overlay || !titleEl || !modalBody || !modalFooter) return;

  titleEl.textContent = isEdit ? 'Edit group' : 'Add group';
  modalBody.innerHTML =
    '<div class="form-group"><label for="' + nameId + '">Name</label><input type="text" id="' + nameId + '" class="input" placeholder="My" value="' + escapeHtml(item?.name ?? '') + '"></div>' +
    '<div class="form-group"><label for="' + descId + '">Description</label><input type="text" id="' + descId + '" class="input" placeholder="Optional" value="' + escapeHtml(item?.description ?? '') + '"></div>' +
    '<div class="form-group"><label>PKP IDs permitted</label>' + buildWalletMultiSelect('modal-group-pkp-ids', false) + '</div>' +
    '<div class="form-group"><label>CID hashes permitted</label>' + buildActionsMultiSelect('modal-group-cid-hashes', false) + '</div>';
  modalFooter.innerHTML =
    '<button type="button" class="btn btn-outline" id="modal-all-opts-btn" style="margin-right:auto;">All Options</button>' +
    '<button type="button" class="btn btn-outline" id="modal-cancel-btn">Cancel</button>' +
    '<button type="button" class="btn btn-primary" id="modal-save-btn">' + (isEdit ? 'Save' : 'Add') + '</button>';
  overlay.classList.add('is-open');
  overlay.setAttribute('aria-hidden', 'false');
  const firstInput = modalBody.querySelector('input, select, textarea');
  if (firstInput) firstInput.focus();

  const allOptsBtn = modalFooter.querySelector('#modal-all-opts-btn');
  const cancelBtn = modalFooter.querySelector('#modal-cancel-btn');
  const saveBtn = modalFooter.querySelector('#modal-save-btn');

  const message = document.createElement('p');
  message.setAttribute('role', 'alert');
  modalBody.appendChild(message);
  function validateCounts() {
    const wallets = getSelectedStringValues('modal-group-pkp-ids').length;
    const cids = getSelectedStringValues('modal-group-cid-hashes');
    const actions = cids.length;
    // AccountConfig.addGroup and updateGroup each accept at most 10 of each.
    saveBtn.disabled = wallets > 10 || actions > 10;
    message.textContent = saveBtn.disabled
      ? `Selected ${wallets} wallets and ${actions} actions. Saving requires at most 10 of each. Cancel to keep the current permissions.`
      : '';
    // The group view returns metadata, so an unregistered hash can also
    // appear as the zero sentinel. Make the effect of writing it explicit.
    if (!saveBtn.disabled && cids.includes('0')) {
      message.textContent = 'Saving with All selected permits every action. If you expected specific CIDs, cancel and verify the group before editing.';
    }
  }
  const pickers = modalBody.querySelectorAll('.ms-wrap');
  function enableEditing() {
    pickers.forEach((picker) => {
      picker.inert = false;
      attachGroupMultiSelectLogic(picker.id);
      picker.addEventListener('change', validateCounts);
    });
    allOptsBtn.disabled = false;
    validateCounts();
  }
  // updateGroup replaces permissions. Never submit a partial prefill.
  if (isEdit) {
    saveBtn.disabled = allOptsBtn.disabled = true;
    pickers.forEach((picker) => { picker.inert = true; });
    message.textContent = 'Loading saved permissions…';
    preselectGroupPermissions(item).then((ready) => {
      if (!saveBtn.isConnected) return;
      if (!ready) {
        closeModal();
        return;
      }
      enableEditing();
    }).catch((error) => {
      if (!saveBtn.isConnected) return;
      logError('preselectGroupPermissions', error);
      message.textContent = 'Could not load all saved permissions. Refresh the dashboard and try again.';
    });
  } else {
    enableEditing();
  }
  if (allOptsBtn) allOptsBtn.addEventListener('click', () => {
    selectAllInMultiSelect('modal-group-pkp-ids');
    selectAllInMultiSelect('modal-group-cid-hashes');
    validateCounts();
  });
  if (cancelBtn) cancelBtn.addEventListener('click', closeModal);
  if (saveBtn) saveBtn.addEventListener('click', async () => {
    const name = document.getElementById(nameId).value.trim() || 'Group';
    const desc = document.getElementById(descId).value.trim();
    const pkpIdsPermitted = getSelectedStringValues('modal-group-pkp-ids');
    const cidHashesPermitted = getSelectedStringValues('modal-group-cid-hashes');
    const apiKey = getEffectiveApiKey();
    if (!isAuthenticated() || session !== getListSession()) {
      closeModal();
      showStatus('groups-status', 'Session changed. Reopen the group to continue.', 'error');
      return;
    }
    saveBtn.disabled = true;
    closeModal();
    hideStatus('groups-status');
    try {
      const client = await getClient();
      if (isEdit) {
        const id = normalizeGroupId(item.id);
        showActionProgress('Updating group', `Updating group "${name}".`);
        await client.updateGroup({ apiKey, groupId: id, name, description: desc, pkpIdsPermitted, cidHashesPermitted });
      } else {
        showActionProgress('Creating group', `Creating group "${name}".`);
        await client.addGroup({ apiKey, groupName: name, groupDescription: desc, pkpIdsPermitted, cidHashesPermitted });
      }
      await loadGroups();
      showStatus('groups-status', isEdit ? 'Group updated.' : 'Group created.', 'success');
    } catch (e) {
      logError('saveGroup', e);
      showStatus('groups-status', 'Error: ' + formatError(e), 'error');
    } finally {
      closeActionProgress();
    }
  });
}

function openAddGroupModal() { openGroupModal(); }
function openEditGroupModal(item) { openGroupModal(item); }

// ----- Init -----

export function initGroups() {
  document.getElementById('btn-load-groups')?.addEventListener('click', () => loadGroups());
  document.getElementById('btn-add-group')?.addEventListener('click', () => openAddGroupModal());
}
