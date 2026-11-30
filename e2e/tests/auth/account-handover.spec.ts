import { expect, test } from '@playwright/test';
import { createRequire } from 'node:module';
import { dirname, resolve } from 'node:path';
import { solidityPackedKeccak256, ZeroHash } from 'ethers';

const wallet = '0x1111111111111111111111111111111111111111';
const walletHash = solidityPackedKeccak256(['address'], [wallet]);
// Verified against the deployed test diamond in AccountsTest.test_dashboardHandoverStorageSlot.
const aliasSlot = 0x00e98d6b4d07a5640e45fb7ac19f7fb2689ba8531304e6e6dec16711828625ben;
const ethersBundle = resolve(dirname(createRequire(import.meta.url).resolve('ethers')), '../dist/ethers.umd.min.js');

test('restored wallet sessions show inherited access only after resolving the account', async ({ page }) => {
  await page.route('**/ethers.umd.min.js', route => route.fulfill({ path: ethersBundle }));
  await page.route('**/get_node_chain_config', route => route.fulfill({
    json: { chain_id: 31337, contract_address: '0x' + '33'.repeat(20) },
  }));
  let master = '0x' + '22'.repeat(32);
  let releaseRead!: () => void;
  const pending = new Promise<void>(resolve => { releaseRead = resolve; });
  let startedRead!: () => void;
  const requested = new Promise<void>(resolve => { startedRead = resolve; });
  await page.route('http://127.0.0.1:8545/**', async route => {
    const body = route.request().postDataJSON();
    const replies = [];
    for (const call of Array.isArray(body) ? body : [body]) {
      let result = '0x' + '20'.padStart(64, '0') + '0'.repeat(64); // empty ABI array for dashboard lists
      if (call.method === 'eth_chainId') result = '0x7a69';
      if (call.method === 'eth_getStorageAt') {
        expect(BigInt(call.params[1])).toBe(aliasSlot);
        startedRead();
        await pending;
        result = master;
      }
      replies.push({ id: call.id, jsonrpc: '2.0', result });
    }
    await route.fulfill({ json: Array.isArray(body) ? replies : replies[0] });
  });

  await page.goto('./');
  await page.evaluate(({ wallet, walletHash }) => {
    sessionStorage.setItem('accountconfig_mode', 'sovereign');
    sessionStorage.setItem('accountconfig_chainsecured_wallet', wallet);
    sessionStorage.setItem('accountconfig_chainsecured_hash', walletHash);
  }, { wallet, walletHash });
  const notice = page.locator('#account-handover-notice');
  const heading = notice.locator('strong');
  const inherited = 'This wallet became admin of an existing account';
  await page.reload();
  await requested;
  try {
    await expect(notice).toBeHidden();
  } finally {
    releaseRead();
  }
  await expect(notice).toBeVisible();
  await expect(heading).toHaveText(inherited);
  await expect(notice.getByRole('link', { name: 'usage keys' })).toHaveAttribute('href', '#section-usage-keys');
  if (process.env.AGENT_SCREENSHOTS === '1') {
    await notice.screenshot({ path: test.info().outputPath('recipient-notice.png') });
  }

  master = walletHash;
  await page.reload();
  await expect(heading).toHaveText(inherited); // the lookup has completed
  await expect(notice).toBeHidden();

  master = ZeroHash;
  await page.reload();
  await expect(notice).toBeVisible();
  await expect(heading).toHaveText('If you received this account, review inherited access');
  await page.locator('#account-dropdown-trigger').click();
  await page.locator('#account-signout-btn').click();
  await expect(notice).toBeHidden();
});
