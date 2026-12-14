// SPDX-License-Identifier: MIT
pragma solidity =0.8.28;

import {BaseTest} from "./helpers/BaseTest.sol";
import {DiamondDeploy} from "./helpers/DiamondDeploy.sol";
import {AppStorage} from "../contracts/AccountConfigFacets/AppStorage.sol";
import {AccountConfig} from "../contracts/AccountConfig.sol";
import {ViewsFacet} from "../contracts/AccountConfigFacets/ViewsFacet.sol";
import {WritesFacet} from "../contracts/AccountConfigFacets/WritesFacet.sol";
import {APIConfigFacet} from "../contracts/AccountConfigFacets/APIConfigFacet.sol";
import {BillingFacet} from "../contracts/AccountConfigFacets/BillingFacet.sol";
import {DiamondInit} from "../contracts/AccountConfigFacets/DiamondInit.sol";
import {DiamondCutFacet} from "../libraries/diamond/DiamondCutFacet.sol";
import {DiamondLoupeFacet} from "../libraries/diamond/DiamondLoupeFacet.sol";
import {OwnershipFacet} from "../libraries/diamond/OwnershipFacet.sol";
import {IDiamond} from "../interfaces/IDiamond.sol";
import {LegacyViewsFacet} from "./legacy/LegacyViewsFacet.sol";
import {Test} from "forge-std/Test.sol";

/// @notice Tests for the atomic metadata-bearing views added to ViewsFacet:
///         `resolveToMaster`, `getProtectedWalletsWithMeta`, `getWalletDerivationWithMeta`,
///         `canExecuteActionWithMeta`, `canUseWalletInActionWithMeta`, and
///         `canExecuteActionAndUseWalletWithMeta`.
contract ViewsMetaTest is BaseTest {
    uint256 internal constant MASTER = 0x1001;
    uint256 internal constant USAGE_EXPIRING = 0x2001;
    uint256 internal constant USAGE_NEVER = 0x2002;
    uint256 internal constant USAGE_WILDCARD = 0x2003;
    uint256 internal constant UNKNOWN = 0x9999;

    uint256 internal constant CID_ALLOWED = uint256(keccak256("cid-allowed"));
    uint256 internal constant CID_OTHER = uint256(keccak256("cid-other"));
    address internal walletAllowed = makeAddr("walletAllowed");
    address internal walletOther = makeAddr("walletOther");
    uint256 internal derivationPath;

    uint256 internal groupId;
    uint256 internal expiration;

    function setUp() public override {
        super.setUp();
        derivationPath = wp(uint256(keccak256("views-meta-path")));
        expiration = block.timestamp + 1 days;

        vm.startPrank(apiPayer);
        writes.newAccount(MASTER, true, "master", "", user);
        writes.registerWalletDerivation(MASTER, walletAllowed, derivationPath, "w", "");

        uint256[] memory cids = new uint256[](1);
        cids[0] = CID_ALLOWED;
        address[] memory wallets = new address[](1);
        wallets[0] = walletAllowed;
        groupId = writes.addGroup(MASTER, "g1", "", cids, wallets);

        uint256[] memory empty = new uint256[](0);
        uint256[] memory execGroups = new uint256[](1);
        execGroups[0] = groupId;
        writes.setUsageApiKey(
            MASTER,
            USAGE_EXPIRING,
            expiration,
            0,
            "expiring",
            "",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            execGroups
        );
        writes.setUsageApiKey(
            MASTER,
            USAGE_NEVER,
            0,
            0,
            "never",
            "",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            execGroups
        );

        uint256[] memory wildcard = new uint256[](1);
        wildcard[0] = 0;
        writes.setUsageApiKey(
            MASTER,
            USAGE_WILDCARD,
            expiration,
            0,
            "wildcard",
            "",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            wildcard
        );
        vm.stopPrank();
    }

    function test_resolveToMaster_handlesMasterUsageAliasUnknownAndRemoved() public {
        assertEq(views_.resolveToMaster(MASTER), MASTER);
        assertEq(views_.resolveToMaster(USAGE_EXPIRING), MASTER);
        assertEq(views_.resolveToMaster(USAGE_NEVER), MASTER);
        assertEq(views_.resolveToMaster(UNKNOWN), 0);

        address newAdmin = makeAddr("newAdmin");
        vm.prank(apiPayer);
        writes.convertToChainSecuredAccount(MASTER, newAdmin);
        assertEq(views_.resolveToMaster(apiKeyHashOf(newAdmin)), MASTER);

        vm.prank(newAdmin);
        writes.removeUsageApiKey(MASTER, USAGE_EXPIRING);
        assertEq(views_.resolveToMaster(USAGE_EXPIRING), 0);
    }

    function test_permissionMetaViews_matchExistingViewsAndTrackBlockAndExpiration() public {
        vm.roll(42_123);

        // Expiring scoped usage key: allowed on (CID_ALLOWED, walletAllowed), denied elsewhere.
        (bool execOk, uint256 masterHash, uint256 exp, uint256 blk) =
            views_.canExecuteActionWithMeta(USAGE_EXPIRING, CID_ALLOWED);
        assertTrue(execOk);
        assertEq(execOk, views_.canExecuteAction(USAGE_EXPIRING, CID_ALLOWED));
        assertEq(masterHash, MASTER);
        assertEq(exp, expiration);
        assertEq(blk, 42_123);

        (bool walletOk, uint256 wMaster, uint256 wExp, uint256 wBlk) =
            views_.canUseWalletInActionWithMeta(USAGE_EXPIRING, CID_ALLOWED, walletAllowed);
        assertTrue(walletOk);
        assertEq(walletOk, views_.canUseWalletInAction(USAGE_EXPIRING, CID_ALLOWED, walletAllowed));
        assertEq(wMaster, MASTER);
        assertEq(wExp, expiration);
        assertEq(wBlk, 42_123);

        (bool cExec, bool cWallet, uint256 cMaster, uint256 cExp, uint256 cBlk) =
            views_.canExecuteActionAndUseWalletWithMeta(USAGE_EXPIRING, CID_ALLOWED, walletAllowed);
        assertTrue(cExec);
        assertTrue(cWallet);
        (bool baseExec, bool baseWallet) =
            views_.canExecuteActionAndUseWallet(USAGE_EXPIRING, CID_ALLOWED, walletAllowed);
        assertEq(cExec, baseExec);
        assertEq(cWallet, baseWallet);
        assertEq(cMaster, MASTER);
        assertEq(cExp, expiration);
        assertEq(cBlk, 42_123);

        (cExec, cWallet, cMaster, cExp, cBlk) =
            views_.canExecuteActionAndUseWalletWithMeta(USAGE_EXPIRING, CID_ALLOWED, walletOther);
        assertTrue(cExec);
        assertFalse(cWallet);
        assertEq(cMaster, MASTER);
        assertEq(cExp, expiration);
        assertEq(cBlk, 42_123);

        // Never-expiring key reports expiration == 0.
        (execOk, masterHash, exp, blk) = views_.canExecuteActionWithMeta(USAGE_NEVER, CID_ALLOWED);
        assertTrue(execOk);
        assertEq(masterHash, MASTER);
        assertEq(exp, 0);
        assertEq(blk, 42_123);

        // Wildcard key can execute any CID, but wallet use still requires a matching group.
        (cExec, cWallet, cMaster, cExp, cBlk) =
            views_.canExecuteActionAndUseWalletWithMeta(USAGE_WILDCARD, CID_OTHER, walletAllowed);
        assertTrue(cExec);
        assertFalse(cWallet);
        assertEq(cMaster, MASTER);
        assertEq(cExp, expiration);
        assertEq(cBlk, 42_123);

        // Master key itself has no usage-key execution grants.
        (execOk, masterHash, exp, blk) = views_.canExecuteActionWithMeta(MASTER, CID_ALLOWED);
        assertFalse(execOk);
        assertEq(masterHash, MASTER);
        assertEq(exp, 0);
        assertEq(blk, 42_123);

        // Once expired, all three meta views deny and still report the authoritative metadata.
        vm.roll(42_999);
        vm.warp(expiration);
        (execOk, masterHash, exp, blk) =
            views_.canExecuteActionWithMeta(USAGE_EXPIRING, CID_ALLOWED);
        assertFalse(execOk);
        assertEq(masterHash, MASTER);
        assertEq(exp, expiration);
        assertEq(blk, 42_999);

        (walletOk, wMaster, wExp, wBlk) =
            views_.canUseWalletInActionWithMeta(USAGE_EXPIRING, CID_ALLOWED, walletAllowed);
        assertFalse(walletOk);
        assertEq(wMaster, MASTER);
        assertEq(wExp, expiration);
        assertEq(wBlk, 42_999);

        (cExec, cWallet, cMaster, cExp, cBlk) =
            views_.canExecuteActionAndUseWalletWithMeta(USAGE_EXPIRING, CID_ALLOWED, walletAllowed);
        assertFalse(cExec);
        assertFalse(cWallet);
        assertEq(cMaster, MASTER);
        assertEq(cExp, expiration);
        assertEq(cBlk, 42_999);
    }

    function test_permissionMetaViews_unknownOrRemovedKeyReverts() public {
        vm.expectRevert(abi.encodeWithSelector(AppStorage.AccountDoesNotExist.selector, UNKNOWN));
        views_.canExecuteActionWithMeta(UNKNOWN, CID_ALLOWED);

        vm.expectRevert(abi.encodeWithSelector(AppStorage.AccountDoesNotExist.selector, UNKNOWN));
        views_.canUseWalletInActionWithMeta(UNKNOWN, CID_ALLOWED, walletAllowed);

        vm.expectRevert(abi.encodeWithSelector(AppStorage.AccountDoesNotExist.selector, UNKNOWN));
        views_.canExecuteActionAndUseWalletWithMeta(UNKNOWN, CID_ALLOWED, walletAllowed);

        vm.prank(apiPayer);
        writes.removeUsageApiKey(MASTER, USAGE_EXPIRING);

        vm.expectRevert(
            abi.encodeWithSelector(AppStorage.AccountDoesNotExist.selector, USAGE_EXPIRING)
        );
        views_.canExecuteActionWithMeta(USAGE_EXPIRING, CID_ALLOWED);
    }

    function test_getWalletDerivationWithMeta_returnsPathMasterAndBlock() public {
        vm.roll(777);
        (uint256 path, uint256 masterHash, uint256 blk) =
            views_.getWalletDerivationWithMeta(USAGE_NEVER, walletAllowed);
        assertEq(path, derivationPath);
        assertEq(masterHash, MASTER);
        assertEq(blk, 777);

        // Unregistered wallet returns 0 without reverting.
        (path, masterHash, blk) = views_.getWalletDerivationWithMeta(USAGE_NEVER, walletOther);
        assertEq(path, 0);
        assertEq(masterHash, MASTER);
        assertEq(blk, 777);

        // Unknown key reverts.
        vm.expectRevert(abi.encodeWithSelector(AppStorage.AccountDoesNotExist.selector, UNKNOWN));
        views_.getWalletDerivationWithMeta(UNKNOWN, walletAllowed);
    }

    function test_getProtectedWalletsWithMeta_tracksConvertAndTransfer() public {
        vm.roll(100);
        (address admin, address billingWallet, uint256 masterHash, uint256 blk) =
            views_.getProtectedWalletsWithMeta(USAGE_NEVER);
        assertEq(admin, user);
        assertEq(billingWallet, user);
        assertEq(masterHash, MASTER);
        assertEq(blk, 100);

        address chainSecuredAdmin = makeAddr("chainSecuredAdmin");
        vm.roll(101);
        vm.prank(apiPayer);
        writes.convertToChainSecuredAccount(MASTER, chainSecuredAdmin);

        (admin, billingWallet, masterHash, blk) = views_.getProtectedWalletsWithMeta(USAGE_NEVER);
        assertEq(admin, chainSecuredAdmin);
        assertEq(billingWallet, user, "billing wallet stays on original account wallet");
        assertEq(masterHash, MASTER);
        assertEq(blk, 101);

        address successor = makeAddr("successor");
        vm.roll(102);
        vm.prank(chainSecuredAdmin);
        writes.transferChainSecuredAccountOwnership(MASTER, successor);

        (admin, billingWallet, masterHash, blk) =
            views_.getProtectedWalletsWithMeta(apiKeyHashOf(successor));
        assertEq(admin, successor);
        assertEq(billingWallet, user);
        assertEq(masterHash, MASTER);
        assertEq(blk, 102);

        vm.expectRevert(abi.encodeWithSelector(AppStorage.AccountDoesNotExist.selector, UNKNOWN));
        views_.getProtectedWalletsWithMeta(UNKNOWN);
    }

    /// @notice Keys beyond the legacy 1,000-key `listApiKeys` page still resolve
    ///         in O(1) via `*WithMeta` views.
    function test_tailUsageKeyPastIndex1000_resolvesAtomicallyInO1() public {
        uint256[] memory empty = new uint256[](0);
        uint256[] memory execGroups = new uint256[](1);
        execGroups[0] = groupId;

        vm.startPrank(apiPayer);
        uint256 tailKey = 0;
        for (uint256 i = 0; i < 1_005; i++) {
            uint256 keyHash = uint256(keccak256(abi.encode("tail-key", i)));
            writes.setUsageApiKey(
                MASTER,
                keyHash,
                expiration + i,
                0,
                "",
                "",
                false,
                false,
                false,
                empty,
                empty,
                empty,
                execGroups
            );
            tailKey = keyHash;
        }
        vm.stopPrank();

        vm.roll(88_000);
        (bool allowed, uint256 masterHash, uint256 exp, uint256 blk) =
            views_.canExecuteActionWithMeta(tailKey, CID_ALLOWED);
        assertTrue(allowed);
        assertEq(masterHash, MASTER);
        assertEq(exp, expiration + 1_004);
        assertEq(blk, 88_000);

        (bool walletOk, uint256 wMaster, uint256 wExp, uint256 wBlk) =
            views_.canUseWalletInActionWithMeta(tailKey, CID_ALLOWED, walletAllowed);
        assertTrue(walletOk);
        assertEq(wMaster, MASTER);
        assertEq(wExp, expiration + 1_004);
        assertEq(wBlk, 88_000);
    }

    function test_adminAliasInputs_matchBaseViewsAndResolveToMaster() public {
        address chainSecuredAdmin = makeAddr("aliasAdmin");
        vm.prank(apiPayer);
        writes.convertToChainSecuredAccount(MASTER, chainSecuredAdmin);
        uint256 aliasHash = apiKeyHashOf(chainSecuredAdmin);

        vm.roll(55_555);
        // Admin alias has no usage-key execution grants, mirroring the master key.
        (bool execOk, uint256 m1, uint256 e1, uint256 b1) =
            views_.canExecuteActionWithMeta(aliasHash, CID_ALLOWED);
        assertFalse(execOk);
        assertEq(execOk, views_.canExecuteAction(aliasHash, CID_ALLOWED));
        assertEq(m1, MASTER);
        assertEq(e1, 0);
        assertEq(b1, 55_555);

        (bool walletOk, uint256 m2, uint256 e2, uint256 b2) =
            views_.canUseWalletInActionWithMeta(aliasHash, CID_ALLOWED, walletAllowed);
        assertFalse(walletOk);
        assertEq(walletOk, views_.canUseWalletInActionFast(aliasHash, CID_ALLOWED, walletAllowed));
        assertEq(m2, MASTER);
        assertEq(e2, 0);
        assertEq(b2, 55_555);

        (bool cExec, bool cWallet, uint256 m3, uint256 e3, uint256 b3) =
            views_.canExecuteActionAndUseWalletWithMeta(aliasHash, CID_ALLOWED, walletAllowed);
        assertFalse(cExec);
        assertFalse(cWallet);
        assertEq(m3, MASTER);
        assertEq(e3, 0);
        assertEq(b3, 55_555);

        // Wallet derivation resolves through the admin alias to the same master and path.
        (uint256 path, uint256 m4, uint256 b4) =
            views_.getWalletDerivationWithMeta(aliasHash, walletAllowed);
        assertEq(path, derivationPath);
        assertEq(path, views_.getWalletDerivation(aliasHash, walletAllowed));
        assertEq(m4, MASTER);
        assertEq(b4, 55_555);
    }

    function test_squatEviction_rebindsUsageKeyToOwnMaster() public {
        address victim = makeAddr("squatVictim");
        uint256 victimHash = apiKeyHashOf(victim);
        uint256[] memory empty = new uint256[](0);
        uint256[] memory execGroups = new uint256[](1);
        execGroups[0] = groupId;

        // MASTER squats `victimHash` as a usage key.
        vm.prank(apiPayer);
        writes.setUsageApiKey(
            MASTER,
            victimHash,
            expiration,
            0,
            "squatted",
            "",
            false,
            false,
            false,
            empty,
            empty,
            empty,
            execGroups
        );
        assertEq(views_.resolveToMaster(victimHash), MASTER);
        (bool allowedBefore, uint256 masterBefore,,) =
            views_.canExecuteActionWithMeta(victimHash, CID_ALLOWED);
        assertTrue(allowedBefore);
        assertEq(masterBefore, MASTER);

        // Victim claims their own ChainSecured account, evicting the squatted usage key.
        vm.roll(66_000);
        vm.prank(victim);
        writes.newChainSecuredAccount("victim", "");

        assertEq(views_.resolveToMaster(victimHash), victimHash);
        (bool allowedAfter, uint256 masterAfter, uint256 expAfter, uint256 blkAfter) =
            views_.canExecuteActionWithMeta(victimHash, CID_ALLOWED);
        assertFalse(allowedAfter);
        assertEq(masterAfter, victimHash);
        assertEq(expAfter, 0);
        assertEq(blkAfter, 66_000);
    }

    function _pkpOwnerSlot(address pkpId) internal pure returns (bytes32) {
        bytes32 base = keccak256("com.litprotocol.accountconfig.storage");
        bytes32 mapSlot = bytes32(uint256(base) + 18);
        return keccak256(abi.encode(pkpId, mapSlot));
    }

    function _pathOwnerSlot(uint256 path) internal pure returns (bytes32) {
        bytes32 base = keccak256("com.litprotocol.accountconfig.storage");
        bytes32 mapSlot = bytes32(uint256(base) + 19);
        return keccak256(abi.encode(path, mapSlot));
    }

    function test_getWalletDerivationWithMeta_crossAccountRevertsMatchBaseView() public {
        uint256 otherOwner = 0xDEAD;

        // Case 1: PKP owned by another account -> both views revert identically.
        vm.store(address(views_), _pkpOwnerSlot(walletAllowed), bytes32(otherOwner));
        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector, "PKP owned by another account"
            )
        );
        views_.getWalletDerivation(USAGE_NEVER, walletAllowed);

        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector, "PKP owned by another account"
            )
        );
        views_.getWalletDerivationWithMeta(USAGE_NEVER, walletAllowed);

        // Restore PKP owner; Case 2: derivation path owned by another account -> both revert identically.
        vm.store(address(views_), _pkpOwnerSlot(walletAllowed), bytes32(MASTER));
        vm.store(address(views_), _pathOwnerSlot(derivationPath), bytes32(otherOwner));

        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector, "derivation path owned by another account"
            )
        );
        views_.getWalletDerivation(USAGE_NEVER, walletAllowed);

        vm.expectRevert(
            abi.encodeWithSelector(
                AppStorage.InvalidRequest.selector, "derivation path owned by another account"
            )
        );
        views_.getWalletDerivationWithMeta(USAGE_NEVER, walletAllowed);
    }
}

/// @notice Verifies an in-place additive Diamond upgrade from LegacyViewsFacet
///         (36 selectors) to the new ViewsFacet (Replace 36 + Add 7, covering
///         `isAccountManaged` plus the 6 metadata views) preserves all existing
///         account state and activates every new selector.
contract ViewsMetaUpgradeTest is Test {
    address internal owner = makeAddr("owner");
    address internal apiPayer = makeAddr("apiPayer");
    address internal user = makeAddr("user");

    function test_additiveViewsFacetUpgradePreservesState() public {
        bytes4[] memory allViews = DiamondDeploy.viewsSelectors();
        // LegacyViewsFacet snapshot implements the first 36 selectors (pre-`isAccountManaged`).
        bytes4[] memory legacyViews = new bytes4[](36);
        for (uint256 i = 0; i < 36; i++) {
            legacyViews[i] = allViews[i];
        }
        bytes4[] memory addedViews = new bytes4[](7);
        for (uint256 i = 0; i < 7; i++) {
            addedViews[i] = allViews[36 + i];
        }

        IDiamond.FacetCut[] memory initCut = new IDiamond.FacetCut[](7);
        initCut[0] = IDiamond.FacetCut(
            address(new DiamondCutFacet()),
            IDiamond.FacetCutAction.Add,
            DiamondDeploy.diamondCutSelectors()
        );
        initCut[1] = IDiamond.FacetCut(
            address(new DiamondLoupeFacet()),
            IDiamond.FacetCutAction.Add,
            DiamondDeploy.diamondLoupeSelectors()
        );
        initCut[2] = IDiamond.FacetCut(
            address(new OwnershipFacet()),
            IDiamond.FacetCutAction.Add,
            DiamondDeploy.ownershipSelectors()
        );
        initCut[3] = IDiamond.FacetCut(
            address(new LegacyViewsFacet()), IDiamond.FacetCutAction.Add, legacyViews
        );
        initCut[4] = IDiamond.FacetCut(
            address(new WritesFacet()), IDiamond.FacetCutAction.Add, DiamondDeploy.writesSelectors()
        );
        initCut[5] = IDiamond.FacetCut(
            address(new APIConfigFacet()),
            IDiamond.FacetCutAction.Add,
            DiamondDeploy.apiConfigSelectors()
        );
        initCut[6] = IDiamond.FacetCut(
            address(new BillingFacet()),
            IDiamond.FacetCutAction.Add,
            DiamondDeploy.billingSelectors()
        );
        DiamondInit init = new DiamondInit();
        address payable diamond = payable(address(
                new AccountConfig(
                    owner, initCut, address(init), abi.encodeWithSelector(DiamondInit.init.selector)
                )
            ));

        address[] memory payers = new address[](1);
        payers[0] = apiPayer;
        vm.prank(owner);
        APIConfigFacet(diamond).setApiPayers(payers);

        uint256 master = 0xAA01;
        uint256 usage = 0xAA02;
        uint256 cid = uint256(keccak256("pre-upgrade-cid"));
        uint256 exp = block.timestamp + 1 hours;

        vm.startPrank(apiPayer);
        WritesFacet(diamond).newAccount(master, true, "pre", "", user);
        uint256[] memory cids = new uint256[](1);
        cids[0] = cid;
        address[] memory noWallets = new address[](0);
        uint256 gid = WritesFacet(diamond).addGroup(master, "g", "", cids, noWallets);
        uint256[] memory empty = new uint256[](0);
        uint256[] memory execGroups = new uint256[](1);
        execGroups[0] = gid;
        WritesFacet(diamond)
            .setUsageApiKey(
                master, usage, exp, 0, "u", "", false, false, false, empty, empty, empty, execGroups
            );
        vm.stopPrank();

        // Cut in the new ViewsFacet: Replace 36 legacy selectors + Add 7 new selectors.
        address newViews = address(new ViewsFacet());
        IDiamond.FacetCut[] memory upgradeCut = new IDiamond.FacetCut[](2);
        upgradeCut[0] = IDiamond.FacetCut(newViews, IDiamond.FacetCutAction.Replace, legacyViews);
        upgradeCut[1] = IDiamond.FacetCut(newViews, IDiamond.FacetCutAction.Add, addedViews);
        vm.prank(owner);
        DiamondCutFacet(diamond).diamondCut(upgradeCut, address(0), "");

        vm.roll(9_001);
        assertTrue(ViewsFacet(diamond).isAccountManaged(master));
        assertTrue(ViewsFacet(diamond).canExecuteAction(usage, cid));
        (bool allowed, uint256 masterHash, uint256 gotExp, uint256 blk) =
            ViewsFacet(diamond).canExecuteActionWithMeta(usage, cid);
        assertTrue(allowed);
        assertEq(masterHash, master);
        assertEq(gotExp, exp);
        assertEq(blk, 9_001);
        assertEq(ViewsFacet(diamond).resolveToMaster(usage), master);
    }
}
