// SPDX-License-Identifier: MIT
pragma solidity =0.8.28;

import {BaseTest} from "./helpers/BaseTest.sol";
import {AppStorage} from "../contracts/AccountConfigFacets/AppStorage.sol";
import {ViewsFacet} from "../contracts/AccountConfigFacets/ViewsFacet.sol";
import {NotContractOwner} from "../libraries/LibDiamond.sol";

contract AccountsTest is BaseTest {
    /// The dashboard reads this slot to distinguish a wallet's original account from an alias.
    function test_dashboardHandoverStorageSlot() public {
        address wallet = 0x1111111111111111111111111111111111111111;
        uint256 walletHash = apiKeyHashOf(wallet);
        uint256 mappingSlot = uint256(keccak256("com.litprotocol.accountconfig.storage")) + 2;
        bytes32 slot = keccak256(abi.encode(walletHash, mappingSlot));
        // Shared with the browser's RPC fixture.
        assertEq(slot, 0x00e98d6b4d07a5640e45fb7ac19f7fb2689ba8531304e6e6dec16711828625be);
        assertEq(vm.load(d.diamond, slot), bytes32(0));

        vm.prank(user);
        writes.newChainSecuredAccount("original", "");
        uint256 master = apiKeyHashOf(user);
        assertEq(uint256(vm.load(d.diamond, keccak256(abi.encode(master, mappingSlot)))), master);
        vm.prank(user);
        writes.transferChainSecuredAccountOwnership(master, wallet);
        assertEq(uint256(vm.load(d.diamond, slot)), master);
    }

    function test_newChainSecuredAccount_writesPersistAndAreReadable() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");

        uint256 hash = apiKeyHashOf(user);
        assertEq(views_.getAccountWalletAddress(hash), user);
        assertEq(views_.getBillingWalletAddress(hash), user);
        assertEq(views_.accountCount(), 1);
        assertEq(views_.indexToAccountHashAt(1), hash);
    }

    function test_newChainSecuredAccount_rejectsDuplicate() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");

        uint256 hash = apiKeyHashOf(user);
        vm.prank(user);
        vm.expectRevert(abi.encodeWithSelector(AppStorage.AccountAlreadyExists.selector, hash));
        writes.newChainSecuredAccount("alice2", "second");
    }

    function test_newAccount_apiPayerCanCreateManagedAccount() public {
        uint256 hash = uint256(keccak256("api-key-1"));
        vm.prank(apiPayer);
        writes.newAccount(hash, true, "managed", "by api payer", user);

        assertEq(views_.getAccountWalletAddress(hash), user);
    }

    function test_newAccount_strangerCannotCreateManagedAccount() public {
        // Non-api-payer can only create unmanaged accounts whose apiKeyHash matches their wallet.
        uint256 hash = uint256(keccak256("api-key-1"));
        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "ChainSecured accounts must be unmanaged."
            )
        );
        writes.newAccount(hash, true, "managed", "no go", stranger);
    }

    function test_newAccount_strangerHashMismatchReverts() public {
        // Even unmanaged, the apiKeyHash for a non-api-payer caller must equal keccak(sender).
        uint256 hash = uint256(keccak256("not-my-hash"));
        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "ChainSecured apiKeyHash must equal the keccak256 of the sender."
            )
        );
        writes.newAccount(hash, false, "x", "x", stranger);
    }

    function test_addGroup_thenListGroups() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        uint256[] memory cidHashes = new uint256[](2);
        cidHashes[0] = uint256(keccak256("cid-a"));
        cidHashes[1] = uint256(keccak256("cid-b"));
        address[] memory pkpIds = new address[](0);

        vm.prank(user);
        uint256 groupId = writes.addGroup(hash, "g1", "first group", cidHashes, pkpIds);
        assertEq(groupId, 1);

        AppStorage.Metadata[] memory groups = views_.listGroups(hash, 0, 10);
        assertEq(groups.length, 1);
        assertEq(groups[0].id, 1);
        assertEq(groups[0].name, "g1");

        ViewsFacet.GroupReturn memory group = views_.listGroupContents(hash, groupId);
        assertEq(group.cidHash.length, 2);
    }

    function test_setUsageApiKey_thenListApiKeys() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        uint256 usageHash = uint256(keccak256("usage-key-1"));
        uint256[] memory empty = new uint256[](0);
        vm.prank(user);
        writes.setUsageApiKey(
            hash,
            usageHash,
            block.timestamp + 7 days,
            0,
            "usage-1",
            "limited usage key",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        ViewsFacet.UsageApiKeyReturn[] memory keys = views_.listApiKeys(hash, 0, 10);
        assertEq(keys.length, 1);
        assertEq(keys[0].apiKeyHash, usageHash);
        assertEq(keys[0].metadata.name, "usage-1");

        // The usage key should resolve to the same master account.
        assertEq(views_.getAccountWalletAddress(usageHash), user);
    }

    function test_setUsageApiKey_rejectsHijackOfAnotherAccount() public {
        // Victim creates a ChainSecured account.
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 victimMaster = apiKeyHashOf(user);

        // Attacker creates their own ChainSecured account, passing the access
        // check on their own hash.
        vm.prank(stranger);
        writes.newChainSecuredAccount("mallory", "evil");

        // Attacker tries to point the victim's master hash at their own account
        // by setting it as one of their usage keys. This must revert instead of
        // overwriting allApiKeyHashesToMaster[victimMaster].
        uint256[] memory empty = new uint256[](0);
        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.AccountAlreadyExists.selector,
                victimMaster
            )
        );
        writes.setUsageApiKey(
            apiKeyHashOf(stranger),
            victimMaster,
            block.timestamp + 7 days,
            0,
            "hijack",
            "hijack",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        // Victim's hash still resolves to the victim.
        assertEq(views_.getAccountWalletAddress(victimMaster), user);
    }

    function test_setUsageApiKey_rejectsUsageKeyOwnedByAnotherAccount() public {
        // Victim creates an account and registers a usage key.
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 victimMaster = apiKeyHashOf(user);

        uint256 usageHash = uint256(keccak256("shared-usage-key"));
        uint256[] memory empty = new uint256[](0);
        vm.prank(user);
        writes.setUsageApiKey(
            victimMaster,
            usageHash,
            block.timestamp + 7 days,
            0,
            "usage-1",
            "victim usage key",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        // Attacker creates their own account and tries to claim the victim's
        // usage-key hash as one of their own usage keys.
        vm.prank(stranger);
        writes.newChainSecuredAccount("mallory", "evil");

        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.AccountAlreadyExists.selector,
                usageHash
            )
        );
        writes.setUsageApiKey(
            apiKeyHashOf(stranger),
            usageHash,
            block.timestamp + 7 days,
            0,
            "steal",
            "steal",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        // The usage key still resolves to the victim.
        assertEq(views_.getAccountWalletAddress(usageHash), user);
    }

    function test_setUsageApiKey_allowsUpdatingOwnUsageKey() public {
        // Re-calling setUsageApiKey for an existing usage key of the same
        // account must still succeed (the guard only blocks cross-account
        // collisions).
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        uint256 usageHash = uint256(keccak256("usage-key-1"));
        uint256[] memory empty = new uint256[](0);
        vm.prank(user);
        writes.setUsageApiKey(
            hash,
            usageHash,
            block.timestamp + 7 days,
            0,
            "usage-1",
            "first",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        // Update it again with new metadata — should not revert.
        vm.prank(user);
        writes.setUsageApiKey(
            hash,
            usageHash,
            block.timestamp + 14 days,
            0,
            "usage-1-updated",
            "second",
            true,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        ViewsFacet.UsageApiKeyReturn[] memory keys = views_.listApiKeys(hash, 0, 10);
        assertEq(keys.length, 1);
        assertEq(keys[0].metadata.name, "usage-1-updated");
    }

    function test_newChainSecuredAccount_reclaimsSquattedUsageKeyHash() public {
        // Attacker onboards, then squats keccak256(victimWallet) as one of their
        // own usage keys BEFORE the victim ever creates an account. Pre-fix this
        // stamped allApiKeyHashesToMaster[victimHash] = attackerMaster and
        // permanently blocked the victim's newChainSecuredAccount.
        vm.prank(stranger);
        writes.newChainSecuredAccount("attacker", "attacker");
        uint256 attackerHash = apiKeyHashOf(stranger);

        uint256 victimHash = apiKeyHashOf(user);
        uint256[] memory empty = new uint256[](0);
        vm.prank(stranger);
        writes.setUsageApiKey(
            attackerHash,
            victimHash, // squat the victim's would-be account hash
            block.timestamp + 7 days,
            0,
            "squat",
            "squat",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        // The squat currently resolves the victim's hash to the attacker.
        assertEq(views_.getAccountWalletAddress(victimHash), stranger);
        assertEq(views_.listApiKeys(attackerHash, 0, 10).length, 1);

        // The victim can still onboard: the sovereign wallet owner reclaims their
        // own account-hash namespace, evicting the squatted usage key.
        vm.prank(user);
        writes.newChainSecuredAccount("victim", "victim");

        // Victim now owns a real master account at their hash.
        assertEq(views_.getAccountWalletAddress(victimHash), user);
        assertEq(views_.getBillingWalletAddress(victimHash), user);

        // The squatted usage key is gone from the attacker's account.
        assertEq(views_.listApiKeys(attackerHash, 0, 10).length, 0);

        // The victim's account is a genuine master (resolves to itself), so a
        // second creation attempt now hard-reverts as a normal duplicate.
        vm.prank(user);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.AccountAlreadyExists.selector,
                victimHash
            )
        );
        writes.newChainSecuredAccount("victim2", "victim2");
    }

    function test_newAccount_doesNotEvictAdminWalletAlias() public {
        // convertToChainSecuredAccount registers keccak256(newAdmin) as an alias
        // that resolves to the master but is NOT a usage key. A later newAccount
        // targeting that alias hash must still hard-revert (never be "reclaimed").
        uint256 managedHash = uint256(keccak256("managed-1"));
        vm.prank(apiPayer);
        writes.newAccount(managedHash, true, "managed", "m", apiPayer);

        vm.prank(apiPayer);
        writes.convertToChainSecuredAccount(managedHash, user);
        uint256 aliasHash = apiKeyHashOf(user);

        // The alias resolves to the underlying master, not to itself.
        assertEq(views_.getAccountWalletAddress(aliasHash), user);

        // The user cannot create a fresh account at their alias hash — it is a
        // legitimate reference to the converted account, not a squat.
        vm.prank(user);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.AccountAlreadyExists.selector,
                aliasHash
            )
        );
        writes.newChainSecuredAccount("dup", "dup");
    }

    function test_addAction_thenListActions_thenRemove() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        uint256 actionHash = uint256(keccak256("action-cid"));
        vm.prank(user);
        writes.addAction(hash, "act1", "first action", actionHash);

        AppStorage.Metadata[] memory actions = views_.listActions(hash, 0, 10);
        assertEq(actions.length, 1);
        assertEq(actions[0].id, actionHash);
        assertEq(actions[0].name, "act1");

        vm.prank(user);
        writes.removeAction(hash, actionHash);

        actions = views_.listActions(hash, 0, 10);
        assertEq(actions.length, 0);
    }

    function test_registerWalletDerivation_storesAndIsListable() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        address pkpAddr = address(0xBEEF);
        vm.prank(user);
        writes.registerWalletDerivation(hash, pkpAddr, wp(42), "pkp-1", "first pkp");

        assertEq(views_.getWalletDerivation(hash, pkpAddr), wp(42));
        AppStorage.PkpData[] memory pkps = views_.listPkps(hash, 0, 10);
        assertEq(pkps.length, 1);
        assertEq(pkps[0].pkpId, pkpAddr);

        // Re-registering same pkp must revert.
        vm.prank(user);
        vm.expectRevert(
            abi.encodeWithSelector(AppStorage.InvalidRequest.selector, "PKP already registered")
        );
        writes.registerWalletDerivation(hash, pkpAddr, wp(43), "dup", "dup");
    }

    function test_removeWalletDerivation_hardDeletesAndCompacts() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        address pkpA = address(0xA11CE);
        address pkpB = address(0xB0B);
        address pkpC = address(0xCA75);
        vm.startPrank(user);
        writes.registerWalletDerivation(hash, pkpA, wp(11), "a", "a");
        writes.registerWalletDerivation(hash, pkpB, wp(22), "b", "b");
        writes.registerWalletDerivation(hash, pkpC, wp(33), "c", "c");
        vm.stopPrank();

        // Remove the middle wallet.
        vm.prank(user);
        writes.removeWalletDerivation(hash, pkpB);

        // Derivation path is wiped (hard delete → unrecoverable).
        assertEq(views_.getWalletDerivation(hash, pkpB), 0);

        // listPkps stays gap-free with the survivors (swap-and-pop compaction).
        AppStorage.PkpData[] memory pkps = views_.listPkps(hash, 0, 10);
        assertEq(pkps.length, 2);
        bool sawA;
        bool sawC;
        for (uint256 i = 0; i < pkps.length; i++) {
            if (pkps[i].pkpId == pkpA) sawA = true;
            if (pkps[i].pkpId == pkpC) sawC = true;
            assertTrue(pkps[i].pkpId != pkpB, "deleted pkp still listed");
        }
        assertTrue(sawA && sawC, "survivors missing after compaction");

        // The address can be registered again after deletion (metadata fully cleared).
        vm.prank(user);
        writes.registerWalletDerivation(hash, pkpB, wp(44), "b2", "b2");
        assertEq(views_.getWalletDerivation(hash, pkpB), wp(44));
    }

    function test_registerWalletDerivation_crossAccountHijackReverts() public {
        // Victim registers a wallet; its derivationPath is public on-chain.
        vm.prank(user);
        writes.newChainSecuredAccount("victim", "victim");
        uint256 victimHash = apiKeyHashOf(user);

        address pkpAddr = address(0xBEEF);
        vm.prank(user);
        writes.registerWalletDerivation(victimHash, pkpAddr, wp(42), "v", "v");
        assertEq(views_.getPkpOwnerMaster(pkpAddr), victimHash);

        // Attacker with their own account cannot register the victim's pkpId,
        // even though the attacker's account has no entry for it.
        vm.prank(stranger);
        writes.newChainSecuredAccount("attacker", "attacker");
        uint256 attackerHash = apiKeyHashOf(stranger);

        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "PKP owned by another account"
            )
        );
        writes.registerWalletDerivation(attackerHash, pkpAddr, wp(42), "a", "a");
    }

    function test_pkpOwnerBinding_survivesRemoveWalletDerivation() public {
        vm.prank(user);
        writes.newChainSecuredAccount("victim", "victim");
        uint256 victimHash = apiKeyHashOf(user);
        vm.prank(stranger);
        writes.newChainSecuredAccount("attacker", "attacker");
        uint256 attackerHash = apiKeyHashOf(stranger);

        address pkpAddr = address(0xBEEF);
        vm.prank(user);
        writes.registerWalletDerivation(victimHash, pkpAddr, wp(42), "v", "v");
        vm.prank(user);
        writes.removeWalletDerivation(victimHash, pkpAddr);

        // Binding is kept after the hard delete.
        assertEq(views_.getPkpOwnerMaster(pkpAddr), victimHash);

        // Attacker still cannot claim the deleted address.
        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "PKP owned by another account"
            )
        );
        writes.registerWalletDerivation(attackerHash, pkpAddr, wp(42), "a", "a");

        // The original owner can re-register (recovery / re-add after delete).
        vm.prank(user);
        writes.registerWalletDerivation(victimHash, pkpAddr, wp(42), "v2", "v2");
        assertEq(views_.getWalletDerivation(victimHash, pkpAddr), wp(42));
        assertEq(views_.getPkpOwnerMaster(pkpAddr), victimHash);
    }

    /// @dev Storage slot of `pkpIdToOwnerMaster[pkpId]`. The mapping is at field
    ///      index 18 (counting the two EnumerableSet fields as 2 slots each) at
    ///      base slot keccak256("com.litprotocol.accountconfig.storage"). Used to
    ///      plant the pre-fix on-chain state that the public API can no longer
    ///      create.
    function _pkpOwnerSlot(address pkpId) internal pure returns (bytes32) {
        bytes32 base = keccak256("com.litprotocol.accountconfig.storage");
        bytes32 mapSlot = bytes32(uint256(base) + 18);
        return keccak256(abi.encode(pkpId, mapSlot));
    }

    /// @dev Storage slot of `pathToOwnerMaster[derivationPath]`. Appended
    ///      immediately after pkpIdToOwnerMaster, so field index 19.
    function _pathOwnerSlot(
        uint256 derivationPath
    ) internal pure returns (bytes32) {
        bytes32 base = keccak256("com.litprotocol.accountconfig.storage");
        bytes32 mapSlot = bytes32(uint256(base) + 19);
        return keccak256(abi.encode(derivationPath, mapSlot));
    }

    /// The core path-aliasing attack: the private key is a stateless function of
    /// the derivationPath, and paths are public. The #575 pkpId binding only
    /// protects the address label, so an attacker could register a FRESH,
    /// self-owned pkpId carrying the victim's public path and drive the node to
    /// release the victim's key. The path first-owner binding blocks that at
    /// registration — note the attacker uses a DIFFERENT pkpId than the victim,
    /// so it is the path binding, not the pkpId binding, doing the work.
    function test_registerWalletDerivation_pathAliasingAcrossAccountsReverts()
        public
    {
        uint256 victimPath = wp(42);

        vm.prank(user);
        writes.newChainSecuredAccount("victim", "victim");
        uint256 victimHash = apiKeyHashOf(user);
        address victimPkp = address(0xBEEF);
        vm.prank(user);
        writes.registerWalletDerivation(
            victimHash,
            victimPkp,
            victimPath,
            "v",
            "v"
        );
        assertEq(views_.getPathOwnerMaster(victimPath), victimHash);

        vm.prank(stranger);
        writes.newChainSecuredAccount("attacker", "attacker");
        uint256 attackerHash = apiKeyHashOf(stranger);

        // Fresh pkpId label the attacker legitimately owns, aliased to the
        // victim's path. The pkpId binding would let this through (new address);
        // the path binding is what must revert.
        address attackerPkp = address(0xF00D);
        assertEq(views_.getPkpOwnerMaster(attackerPkp), 0);

        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "derivation path owned by another account"
            )
        );
        writes.registerWalletDerivation(
            attackerHash,
            attackerPkp,
            victimPath,
            "a",
            "a"
        );
    }

    function test_pathOwnerBinding_survivesRemoveAndAllowsOwnerReRegister()
        public
    {
        uint256 path = wp(42);

        vm.prank(user);
        writes.newChainSecuredAccount("victim", "victim");
        uint256 victimHash = apiKeyHashOf(user);
        vm.prank(stranger);
        writes.newChainSecuredAccount("attacker", "attacker");
        uint256 attackerHash = apiKeyHashOf(stranger);

        address victimPkp = address(0xBEEF);
        vm.prank(user);
        writes.registerWalletDerivation(victimHash, victimPkp, path, "v", "v");

        // Hard delete wipes the account-local entry, but the path binding is
        // kept (symmetric with the pkpId binding) so the key stays claimable
        // only by its first owner.
        vm.prank(user);
        writes.removeWalletDerivation(victimHash, victimPkp);
        assertEq(views_.getPathOwnerMaster(path), victimHash);

        // Attacker cannot claim the freed path under any fresh label.
        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "derivation path owned by another account"
            )
        );
        writes.registerWalletDerivation(
            attackerHash,
            address(0xF00D),
            path,
            "a",
            "a"
        );

        // The original owner can re-register the path (recovery flow intact).
        vm.prank(user);
        writes.registerWalletDerivation(victimHash, victimPkp, path, "v2", "v2");
        assertEq(views_.getWalletDerivation(victimHash, victimPkp), path);
    }

    function test_getWalletDerivation_preExistingPathAliasFailsClosed() public {
        uint256 path = wp(42);

        // Attacker holds a legitimate account-local entry keyed on a fresh label
        // pointing at `path` — exactly the stale row a pre-fix aliasing attack
        // would have left behind (pkpId owner = attacker, so the pkpId check
        // passes).
        vm.prank(stranger);
        writes.newChainSecuredAccount("attacker", "attacker");
        uint256 attackerHash = apiKeyHashOf(stranger);
        address attackerPkp = address(0xF00D);
        vm.prank(stranger);
        writes.registerWalletDerivation(
            attackerHash,
            attackerPkp,
            path,
            "a",
            "a"
        );

        // Sanity-check the slot math against the contract's own getter before
        // relying on vm.store (guards against storage-layout drift).
        assertEq(
            uint256(vm.load(address(views_), _pathOwnerSlot(path))),
            attackerHash
        );

        // Simulate post-backfill truth: the VICTIM was the real first owner of
        // the path. (The attacker still owns the pkpId label locally.)
        uint256 victimHash = apiKeyHashOf(user);
        vm.store(address(views_), _pathOwnerSlot(path), bytes32(victimHash));
        assertEq(views_.getPathOwnerMaster(path), victimHash);

        // The node's key-release path resolves via getWalletDerivation with the
        // caller's account hash. The pkpId check passes (attacker owns the
        // label), but the path check now fails closed — neutralizing an alias
        // that predates the upgrade.
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "derivation path owned by another account"
            )
        );
        views_.getWalletDerivation(attackerHash, attackerPkp);
    }

    function test_getWalletDerivation_preExistingHijackFailsClosed() public {
        // Register under the attacker legitimately: sets owner=attacker AND the
        // attacker's account-local pkpData entry (this is the stale row a pre-fix
        // hijack would have left behind).
        vm.prank(stranger);
        writes.newChainSecuredAccount("attacker", "attacker");
        uint256 attackerHash = apiKeyHashOf(stranger);
        address pkpAddr = address(0xBEEF);
        vm.prank(stranger);
        writes.registerWalletDerivation(attackerHash, pkpAddr, wp(42), "a", "a");

        // Sanity: verify our slot math matches the contract's own getter before
        // we rely on vm.store — guards against a silent storage-layout drift.
        assertEq(
            uint256(vm.load(address(views_), _pkpOwnerSlot(pkpAddr))),
            attackerHash
        );

        // Simulate the post-backfill truth: the VICTIM was the real first owner.
        uint256 victimHash = apiKeyHashOf(user);
        vm.store(address(views_), _pkpOwnerSlot(pkpAddr), bytes32(victimHash));
        assertEq(views_.getPkpOwnerMaster(pkpAddr), victimHash);

        // The node's signing path calls getWalletDerivation with the caller's
        // account hash. The attacker still has a local entry, but the view now
        // fails closed because the wallet is owned by another account — this is
        // what neutralizes a hijack that already happened before the upgrade.
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "PKP owned by another account"
            )
        );
        views_.getWalletDerivation(attackerHash, pkpAddr);
    }

    function _registerStrangerWallet() internal returns (uint256 hash, address pkpAddr) {
        vm.prank(stranger);
        writes.newChainSecuredAccount("u", "u");
        hash = apiKeyHashOf(stranger);
        pkpAddr = address(0xBEEF);
        vm.prank(stranger);
        writes.registerWalletDerivation(hash, pkpAddr, wp(42), "a", "a");
        assertEq(views_.getWalletDerivation(hash, pkpAddr), wp(42));
    }

    function _mintStrangerUsageKey(uint256 master, uint256 usageHash) internal {
        uint256[] memory empty = new uint256[](0);
        vm.prank(stranger);
        writes.setUsageApiKey(
            master,
            usageHash,
            0,
            0,
            "execution",
            "",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );
        assertEq(views_.getWalletDerivation(usageHash, address(0xBEEF)), wp(42));
    }

    function test_getWalletDerivation_unboundPkpFailsClosed() public {
        // A local pkpData entry with no pkpId owner binding cannot be produced
        // by any supported path now that the one-time backfill is complete on
        // every live deployment. Resolution must fail closed rather than fall
        // through, so an un-backfilled stale record can never release a key.
        (uint256 hash, address pkpAddr) = _registerStrangerWallet();

        // Clear the binding to reproduce a never-backfilled legacy state.
        vm.store(address(views_), _pkpOwnerSlot(pkpAddr), bytes32(uint256(0)));
        assertEq(views_.getPkpOwnerMaster(pkpAddr), 0);

        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "PKP owned by another account"
            )
        );
        views_.getWalletDerivation(hash, pkpAddr);
    }

    function test_getWalletDerivation_unboundPathFailsClosed() public {
        // Same rule for the derivation-path binding: pkpId bound to the caller
        // but path owner cleared must not resolve.
        (uint256 hash, address pkpAddr) = _registerStrangerWallet();
        assertEq(views_.getPathOwnerMaster(wp(42)), hash);

        vm.store(address(views_), _pathOwnerSlot(wp(42)), bytes32(uint256(0)));
        assertEq(views_.getPathOwnerMaster(wp(42)), 0);

        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "derivation path owned by another account"
            )
        );
        views_.getWalletDerivation(hash, pkpAddr);
    }

    function test_getWalletDerivation_unboundPkpFailsClosedViaUsageKey() public {
        // The node resolves with whatever key hash the request carried, usually
        // a usage key. allApiKeyHashesToMaster maps it to the master, so the
        // fail-closed rule must bite identically through that indirection.
        (uint256 hash, address pkpAddr) = _registerStrangerWallet();
        uint256 usageHash = uint256(keccak256("stranger-usage"));
        _mintStrangerUsageKey(hash, usageHash);

        vm.store(address(views_), _pkpOwnerSlot(pkpAddr), bytes32(uint256(0)));
        assertEq(views_.getPkpOwnerMaster(pkpAddr), 0);

        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "PKP owned by another account"
            )
        );
        views_.getWalletDerivation(usageHash, pkpAddr);
    }

    function test_getWalletDerivation_unboundPathFailsClosedViaUsageKey() public {
        (uint256 hash, address pkpAddr) = _registerStrangerWallet();
        uint256 usageHash = uint256(keccak256("stranger-usage"));
        _mintStrangerUsageKey(hash, usageHash);

        vm.store(address(views_), _pathOwnerSlot(wp(42)), bytes32(uint256(0)));
        assertEq(views_.getPathOwnerMaster(wp(42)), 0);

        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "derivation path owned by another account"
            )
        );
        views_.getWalletDerivation(usageHash, pkpAddr);
    }

    function test_getWalletDerivation_resolvesThroughConvertedAlias() public {
        // convertToChainSecuredAccount adds keccak256(newAdmin) as a second
        // hash that resolves to the same master. Bindings are keyed by the
        // master, so wallets registered before AND after conversion must keep
        // resolving through the original hash and the new alias alike. This
        // guards the fail-closed change against a conversion path that
        // re-keyed ownership and left the alias comparing against 0.
        uint256 managedHash = uint256(keccak256("managed-wallet"));
        vm.prank(apiPayer);
        writes.newAccount(managedHash, true, "managed", "m", apiPayer);
        address preWallet = address(0xB4);
        vm.prank(apiPayer);
        writes.registerWalletDerivation(managedHash, preWallet, wp(7), "pre", "");
        assertEq(views_.getWalletDerivation(managedHash, preWallet), wp(7));

        vm.prank(apiPayer);
        writes.convertToChainSecuredAccount(managedHash, user);
        uint256 aliasHash = apiKeyHashOf(user);

        // Pre-conversion wallet: still bound to the master, visible via both hashes.
        assertEq(views_.getPkpOwnerMaster(preWallet), managedHash);
        assertEq(views_.getPathOwnerMaster(wp(7)), managedHash);
        assertEq(views_.getWalletDerivation(managedHash, preWallet), wp(7));
        assertEq(views_.getWalletDerivation(aliasHash, preWallet), wp(7));

        // Post-conversion wallet registered by the new admin (writes always
        // target the master hash; the alias is a read-side reference only):
        // bindings land on the master and resolve via both hashes.
        address postWallet = address(0xA4);
        vm.prank(user);
        writes.registerWalletDerivation(managedHash, postWallet, wp(8), "post", "");
        assertEq(views_.getPkpOwnerMaster(postWallet), managedHash);
        assertEq(views_.getPathOwnerMaster(wp(8)), managedHash);
        assertEq(views_.getWalletDerivation(aliasHash, postWallet), wp(8));
        assertEq(views_.getWalletDerivation(managedHash, postWallet), wp(8));
    }

    function test_removeWalletDerivation_unregisteredReverts() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        vm.prank(user);
        vm.expectRevert(
            abi.encodeWithSelector(AppStorage.InvalidRequest.selector, "PKP not registered")
        );
        writes.removeWalletDerivation(hash, address(0xDEAD));
    }

    function test_views_unknownAccountReverts() public {
        // Any read that resolves through `getReadOnlyAccount` should revert for a
        // hash that has never been written. Using `getAccountWalletAddress` as the
        // probe — the same revert path covers every account-scoped view.
        uint256 hash = apiKeyHashOf(user);
        vm.expectRevert(abi.encodeWithSelector(AppStorage.AccountDoesNotExist.selector, hash));
        views_.getAccountWalletAddress(hash);
    }

    function test_convertToChainSecured_apiPayerOnly() public {
        // First create a managed account via api payer.
        uint256 hash = uint256(keccak256("managed-key"));
        vm.prank(apiPayer);
        writes.newAccount(hash, true, "managed", "via api payer", apiPayer);

        // Stranger cannot convert.
        vm.prank(stranger);
        vm.expectRevert(
            abi.encodeWithSelector(AppStorage.OnlyApiPayerOrOwner.selector, stranger)
        );
        writes.convertToChainSecuredAccount(hash, user);

        // Api payer can; afterward the new admin wallet hash also resolves.
        vm.prank(apiPayer);
        writes.convertToChainSecuredAccount(hash, user);
        assertEq(views_.getAccountWalletAddress(hash), user);
        assertEq(views_.getAccountWalletAddress(apiKeyHashOf(user)), user);
    }

    function test_convertToChainSecured_secondCallReverts() public {
        // Already-unmanaged accounts can't be re-converted.
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        vm.prank(apiPayer);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "Account is already ChainSecured."
            )
        );
        writes.convertToChainSecuredAccount(hash, stranger);
    }

    function test_setUsageApiKey_rejectsZeroUsageHash() public {
        // Zero is the "does not exist" sentinel. Registering a zero usage hash
        // would claim allApiKeyHashesToMaster[0] and corrupt existence checks.
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 hash = apiKeyHashOf(user);

        uint256[] memory empty = new uint256[](0);
        vm.prank(user);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector,
                "usageApiKeyHash must be non-zero"
            )
        );
        writes.setUsageApiKey(
            hash,
            0,
            block.timestamp + 7 days,
            0,
            "zero",
            "zero",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        // Nothing was registered; the zero slot must stay unclaimed.
        ViewsFacet.UsageApiKeyReturn[] memory keys = views_.listApiKeys(hash, 0, 10);
        assertEq(keys.length, 0);
    }

    function test_setUsageApiKey_rejectsPromotingWalletAlias() public {
        // convertToChainSecuredAccount maps the new admin wallet hash to the
        // account as a resolver alias, but that hash is NOT a usage key.
        // setUsageApiKey must refuse to turn the alias into a usage key —
        // otherwise a later removeUsageApiKey would delete the alias from
        // allApiKeyHashesToMaster and orphan the admin wallet.
        uint256 master = uint256(keccak256("managed-key"));
        vm.prank(apiPayer);
        writes.newAccount(master, true, "managed", "via api payer", apiPayer);
        vm.prank(apiPayer);
        writes.convertToChainSecuredAccount(master, user);

        uint256 aliasHash = apiKeyHashOf(user);
        // Sanity: the alias resolves to the account but is not a usage key.
        assertEq(views_.getAccountWalletAddress(aliasHash), user);

        uint256[] memory empty = new uint256[](0);
        vm.prank(user);
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.AccountAlreadyExists.selector,
                aliasHash
            )
        );
        writes.setUsageApiKey(
            master,
            aliasHash,
            block.timestamp + 7 days,
            0,
            "promote",
            "promote",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            empty
        );

        // The alias is untouched and still resolves to the account.
        assertEq(views_.getAccountWalletAddress(aliasHash), user);
        ViewsFacet.UsageApiKeyReturn[] memory keys = views_.listApiKeys(master, 0, 10);
        assertEq(keys.length, 0);
    }

    // --- Usage API key expiration enforcement (issue #31 / #24 finding 4) ---

    /// @notice Registers a wildcard-execute usage key with the given expiration
    ///         and returns its hash. The key can execute any action in any group.
    function _wildcardUsageKey(
        uint256 master,
        uint256 expiration
    ) internal returns (uint256 usageHash) {
        usageHash = uint256(keccak256("expiring-usage-key"));
        uint256[] memory empty = new uint256[](0);
        uint256[] memory wildcard = new uint256[](1);
        wildcard[0] = 0; // group-0 wildcard: execute in any group
        vm.prank(user);
        writes.setUsageApiKey(
            master,
            usageHash,
            expiration,
            0,
            "expiring",
            "expiring usage key",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            wildcard
        );
    }

    /// @notice Adds a group to `master` holding `cidHash` and `wallet`, pranked
    ///         by `admin` (the account's admin wallet). Post-#62 a wildcard
    ///         usage key authorizes a request only when it resolves to a group
    ///         in its own account, so wildcard tests must register one.
    function _registerActionWalletGroup(
        address admin,
        uint256 master,
        uint256 cidHash,
        address wallet
    ) internal returns (uint256 groupId) {
        uint256[] memory cids = new uint256[](1);
        cids[0] = cidHash;
        address[] memory pkps = new address[](1);
        pkps[0] = wallet;
        vm.prank(admin);
        groupId = writes.addGroup(master, "grp", "", cids, pkps);
    }

    function test_canExecuteAction_deniesExpiredUsageKey() public {
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 master = apiKeyHashOf(user);

        uint256 usageHash = _wildcardUsageKey(master, block.timestamp + 7 days);
        uint256 cidHash = uint256(keccak256("some-action"));

        // A wildcard key is scoped to its own account's groups (#62), so
        // register a group holding this action + wallet for it to resolve to.
        _registerActionWalletGroup(user, master, cidHash, address(0xBEEF));

        // Before expiry the key authorizes execution and wallet use.
        assertTrue(views_.canExecuteAction(usageHash, cidHash));
        assertTrue(views_.canExecuteActionFast(usageHash, cidHash));
        assertTrue(
            views_.canUseWalletInAction(usageHash, cidHash, address(0xBEEF))
        );
        assertTrue(
            views_.canUseWalletInActionFast(usageHash, cidHash, address(0xBEEF))
        );
        (bool canExec, bool canWallet) = views_.canExecuteActionAndUseWallet(
            usageHash,
            cidHash,
            address(0xBEEF)
        );
        assertTrue(canExec);
        assertTrue(canWallet);

        // Warp past the expiration. Every authorization path must now deny.
        vm.warp(block.timestamp + 8 days);

        assertFalse(views_.canExecuteAction(usageHash, cidHash));
        assertFalse(views_.canExecuteActionFast(usageHash, cidHash));
        assertFalse(
            views_.canUseWalletInAction(usageHash, cidHash, address(0xBEEF))
        );
        assertFalse(
            views_.canUseWalletInActionFast(usageHash, cidHash, address(0xBEEF))
        );
        (canExec, canWallet) = views_.canExecuteActionAndUseWallet(
            usageHash,
            cidHash,
            address(0xBEEF)
        );
        assertFalse(canExec);
        assertFalse(canWallet);
    }

    function test_canExecuteAction_deniesKeyExpiredAtCreation() public {
        // A key whose expiration is already in the past must never authorize,
        // even immediately after being written. block.timestamp is warped
        // forward first so an expiration in the past is expressible.
        vm.warp(30 days);
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 master = apiKeyHashOf(user);

        uint256 usageHash = _wildcardUsageKey(master, block.timestamp - 1 days);
        uint256 cidHash = uint256(keccak256("some-action"));

        assertFalse(views_.canExecuteAction(usageHash, cidHash));
        assertFalse(views_.canExecuteActionFast(usageHash, cidHash));
    }

    function test_canExecuteAction_zeroExpirationNeverExpires() public {
        // expiration == 0 is the "never expires" sentinel and must keep
        // authorizing even far into the future.
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 master = apiKeyHashOf(user);

        uint256 usageHash = _wildcardUsageKey(master, 0);
        uint256 cidHash = uint256(keccak256("some-action"));

        // Wildcard keys resolve only against their own account's groups (#62).
        _registerActionWalletGroup(user, master, cidHash, address(0xBEEF));

        assertTrue(views_.canExecuteAction(usageHash, cidHash));

        vm.warp(block.timestamp + 3650 days);
        assertTrue(views_.canExecuteAction(usageHash, cidHash));
        assertTrue(views_.canExecuteActionFast(usageHash, cidHash));
    }

    // --- Wildcard key cross-account PKP scoping (issue #62) ---

    /// @notice A wildcard usage key (executeInGroups=[0]) must NOT let its
    ///         account reach a PKP/wallet that belongs to another account.
    ///         Before the fix, the group-0 short-circuit returned true for any
    ///         (cid, wallet), so account B's wildcard key could run crypto ops
    ///         with account A's PKP in the shared node keystore.
    function test_wildcardKey_cannotUseAnotherAccountsWallet() public {
        // Account A (victim) owns walletA and registers it in a group.
        vm.prank(user);
        writes.newChainSecuredAccount("alice", "primary");
        uint256 masterA = apiKeyHashOf(user);
        uint256 cidHash = uint256(keccak256("shared-action"));
        address walletA = address(0xA11CE);
        _registerActionWalletGroup(user, masterA, cidHash, walletA);

        // Account B (attacker) holds a wildcard usage key but never registers
        // walletA (or any group referencing it).
        vm.prank(stranger);
        writes.newChainSecuredAccount("bob", "primary");
        uint256 masterB = apiKeyHashOf(stranger);
        uint256[] memory empty = new uint256[](0);
        uint256[] memory wildcard = new uint256[](1);
        wildcard[0] = 0;
        uint256 usageB = uint256(keccak256("bob-wildcard-usage"));
        vm.prank(stranger);
        writes.setUsageApiKey(
            masterB,
            usageB,
            0,
            0,
            "bob",
            "",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            wildcard
        );

        // B's wildcard key cannot use A's wallet: no group in B resolves it.
        assertFalse(
            views_.canUseWalletInAction(usageB, cidHash, walletA),
            "wildcard key reached another account's wallet"
        );
        assertFalse(
            views_.canUseWalletInActionFast(usageB, cidHash, walletA),
            "wildcard key (fast) reached another account's wallet"
        );
        (bool canExec, bool canWallet) = views_.canExecuteActionAndUseWallet(
            usageB,
            cidHash,
            walletA
        );
        assertFalse(canWallet, "wildcard key (combined) reached foreign wallet");
        // Arbitrary code execution is allowed independently of PKP access.
        assertTrue(canExec, "wildcard key should execute unregistered action");
        assertTrue(views_.canExecuteAction(usageB, cidHash));
        assertTrue(views_.canExecuteActionFast(usageB, cidHash));

        // Positive control: once B registers its own wallet in its own group,
        // the wildcard key authorizes B's wallet (but still not A's).
        address walletB = address(0xB0B);
        _registerActionWalletGroup(stranger, masterB, cidHash, walletB);
        assertTrue(views_.canUseWalletInAction(usageB, cidHash, walletB));
        assertTrue(views_.canUseWalletInActionFast(usageB, cidHash, walletB));
        assertFalse(views_.canUseWalletInAction(usageB, cidHash, walletA));
        assertFalse(views_.canUseWalletInActionFast(usageB, cidHash, walletA));
    }

    function test_setAdminApiPayerAccount_ownerOnly() public {
        // Owner can (re)assign the admin api payer.
        vm.prank(owner);
        apiConfig.setAdminApiPayerAccount(user);
        assertEq(views_.adminApiPayerAccount(), user);
    }

    function test_setAdminApiPayerAccount_apiPayerCannotSelfPromote() public {
        // A regular api_payer must NOT be able to promote itself (or anyone)
        // to admin api payer — that would let it seize the whole payer set.
        vm.prank(apiPayer);
        vm.expectRevert(abi.encodeWithSelector(NotContractOwner.selector, apiPayer, owner));
        apiConfig.setAdminApiPayerAccount(apiPayer);

        // The existing admin api payer likewise cannot rotate the role itself.
        vm.prank(adminApiPayer);
        vm.expectRevert(
            abi.encodeWithSelector(NotContractOwner.selector, adminApiPayer, owner)
        );
        apiConfig.setAdminApiPayerAccount(adminApiPayer);

        // A stranger obviously cannot either.
        vm.prank(stranger);
        vm.expectRevert(abi.encodeWithSelector(NotContractOwner.selector, stranger, owner));
        apiConfig.setAdminApiPayerAccount(stranger);
    }
}
