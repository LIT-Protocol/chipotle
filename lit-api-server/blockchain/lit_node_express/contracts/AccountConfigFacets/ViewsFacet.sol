/// @title AccountConfigViews
/// @author Brendon Paul
/// @notice View (read-only) functions for AccountConfig diamond.

// SPDX-License-Identifier: MIT
pragma solidity =0.8.28;

import {
    EnumerableSet
} from "@openzeppelin/contracts/utils/structs/EnumerableSet.sol";
import {AppStorage} from "./AppStorage.sol";

contract ViewsFacet {
    using EnumerableSet for EnumerableSet.UintSet;
    using EnumerableSet for EnumerableSet.AddressSet;
    using EnumerableSet for EnumerableSet.StringSet;

    // used for returning data from the listApiKeys function.
    struct UsageApiKeyReturn {
        AppStorage.Metadata metadata; // name and description of the usage api key
        uint256 apiKeyHash; // keccak256 of the base64 encoded api key
        uint256 expiration; // expiration date of the api key
        uint256 balance; // balance of the api key - currently using stripe to manage this.  will be 0.
        uint256[] executeInGroups; // whether the api key can run actions
        bool createGroups; // whether the api key can create groups
        bool deleteGroups; // whether the api key can delete groups
        bool createPKPs; // whether the api key can create PKPs
        uint256[] manageIPFSIdsInGroups; // whether the api key can manage IPFS IDs in groups
        uint256[] addPkpToGroups; // whether the api key can add PKPs to groups
        uint256[] removePkpFromGroups; // whether the api key can remove PKPs from groups
    }

    struct GroupReturn {
        AppStorage.Metadata metadata; // name and description of the group
        uint256[] cidHash; // keccak256 of an action ipfs cid
        address[] pkpId; // wallet address
    }

    struct KeyValueReturn {
        string key;
        string value;
    }

    /// @notice Getters for public state (ABI compatibility with original AccountConfig).
    function adminApiPayerAccount() public view returns (address) {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        return s.adminApiPayerAccount;
    }

    function api_payers() public view returns (address[] memory) {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        return s.api_payers.values();
    }

    function pricingOperator() public view returns (address) {
        return AppStorage.getStorage().pricingOperator;
    }

    function configOperator() public view returns (address) {
        return AppStorage.getStorage().configOperator;
    }

    function pkpCount() public view returns (uint256) {
        return AppStorage.getStorage().pkpCount;
    }
    function accountCount() public view returns (uint256) {
        return AppStorage.getStorage().accountCount;
    }
    function indexToAccountHashAt(uint256 index) public view returns (uint256) {
        return AppStorage.getStorage().indexToAccountHash[index];
    }
    function allPkpIdsAt(uint256 index) public view returns (address) {
        return AppStorage.getStorage().allPkpIds[index];
    }
    function pricingAt(uint256 index) public view returns (uint256) {
        return AppStorage.getStorage().pricing[index];
    }

    function apiPayerCount() public view returns (uint256) {
        return AppStorage.getStorage().api_payers.length();
    }
    function requestedApiPayerCount() public view returns (uint256) {
        return AppStorage.getStorage().requestedApiPayerCount;
    }

    function rebalanceAmount() public view returns (uint256) {
        return AppStorage.getStorage().rebalanceAmount;
    }

    function nodeConfigurationKeys() public view returns (string[] memory) {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        return s.nodeConfigurationKeys.values();
    }
    function nodeConfigurationValue(
        string memory key
    ) public view returns (string memory) {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        return s.nodeConfigurationValues[key];
    }

    function nodeConfigurationValues()
        public
        view
        returns (KeyValueReturn[] memory)
    {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        uint256 length = s.nodeConfigurationKeys.length();
        KeyValueReturn[] memory values = new KeyValueReturn[](length);
        for (uint256 i = 0; i < length; i++) {
            values[i] = KeyValueReturn(
                s.nodeConfigurationKeys.at(i),
                s.nodeConfigurationValues[s.nodeConfigurationKeys.at(i)]
            );
        }
        return values;
    }

    function accountExistsAndIsMutable(
        uint256 apiKeyHash
    ) public view returns (bool) {
        return AppStorage.accountExistsAndIsMutable(apiKeyHash, msg.sender);
    }

    /// @notice Return true for API-mode accounts, false for ChainSecured accounts.
    /// @dev Caller-independent. Resolves master keys, usage keys (including expired keys),
    ///      and registered admin-wallet aliases. Reverts with AccountDoesNotExist for
    ///      unknown or removed key hashes. This is mode inspection, not authorization.
    /// @param apiKeyHash The account, usage-key, or registered admin-wallet identity hash.
    /// @return Whether the resolved account is managed by the API.
    function isAccountManaged(uint256 apiKeyHash) public view returns (bool) {
        return getReadOnlyAccount(apiKeyHash).managed;
    }

    /// @notice Return the admin/owner wallet address for the account that owns the given API key.
    /// @dev Works with both master and usage API key hashes (resolves via allApiKeyHashesToMaster).
    ///      The admin wallet is set at account creation and is not necessarily the transaction creator.
    /// @param apiKeyHash Account identity hash. Accepts either keccak256 of a master or usage
    ///        API key (base64-encoded) — the API-key flow — or keccak256(walletAddress) for
    ///        ChainSecured callers, whose on-chain identity is derived from their wallet rather
    ///        than a secret API key.
    /// @return The admin/owner wallet address stored on the resolved master account.
    function getAccountWalletAddress(
        uint256 apiKeyHash
    ) public view returns (address) {
        AppStorage.Account storage account = getReadOnlyAccount(apiKeyHash);
        return account.adminWalletAddress;
    }

    /// @notice Return the billing wallet address for the account that owns the given API key.
    /// @dev Works with both master and usage API key hashes (resolves via allApiKeyHashesToMaster).
    ///      The billing wallet is set at account creation and is not necessarily the transaction creator.
    /// @param apiKeyHash Account identity hash. Accepts either keccak256 of a master or usage
    ///        API key (base64-encoded) — the API-key flow — or keccak256(walletAddress) for
    ///        ChainSecured callers, whose on-chain identity is derived from their wallet rather
    ///        than a secret API key.
    /// @return The billing wallet address stored on the resolved master account.
    function getBillingWalletAddress(
        uint256 apiKeyHash
    ) public view returns (address) {
        AppStorage.Account storage account = getReadOnlyAccount(apiKeyHash);
        if (account.billingWalletAddress == address(0)) {
            // older accounts may not have a billing wallet address
            return account.adminWalletAddress;
        }
        return account.billingWalletAddress;
    }

    /// @notice Resolve any API key or admin-wallet alias hash to its owning master account hash.
    /// @dev Returns 0 if the hash is unregistered or has been removed.
    /// @param apiKeyHash Keccak256 hash of a master key, usage key, or admin-wallet alias.
    /// @return The owning master account's apiKeyHash, or 0 if unregistered.
    function resolveToMaster(uint256 apiKeyHash) public view returns (uint256) {
        return AppStorage.getStorage().allApiKeyHashesToMaster[apiKeyHash];
    }

    /// @notice Return the account's admin and effective billing wallets along with its
    ///         owning master account hash and the evaluated block number.
    /// @dev Atomic single-call companion to `getAccountWalletAddress` and
    ///      `getBillingWalletAddress`. `billingWallet` falls back to `adminWallet` for
    ///      legacy accounts without a dedicated billing wallet. Reverts with
    ///      `AccountDoesNotExist` for unknown or removed key hashes.
    /// @param apiKeyHash Account, usage-key, or admin-wallet alias hash.
    /// @return adminWallet The account's current admin wallet address.
    /// @return billingWallet The account's effective billing wallet address.
    /// @return masterAccountHash The owning master account hash.
    /// @return blockNumber The block number at which the view was evaluated.
    function getProtectedWalletsWithMeta(
        uint256 apiKeyHash
    )
        public
        view
        returns (
            address adminWallet,
            address billingWallet,
            uint256 masterAccountHash,
            uint256 blockNumber
        )
    {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        masterAccountHash = s.allApiKeyHashesToMaster[apiKeyHash];
        if (masterAccountHash == 0) {
            revert AppStorage.AccountDoesNotExist(apiKeyHash);
        }
        AppStorage.Account storage account = s.accounts[masterAccountHash];
        adminWallet = account.adminWalletAddress;
        billingWallet = account.billingWalletAddress == address(0)
            ? adminWallet
            : account.billingWalletAddress;
        blockNumber = block.number;
    }

    /// @notice Return a wallet's derivation path for the account owning `apiKeyHash`.
    /// @dev Enforces global first-owner and path-aliasing bindings; reverts with
    ///      `AccountDoesNotExist` for unknown or removed key hashes.
    /// @param apiKeyHash Account, usage-key, or admin-wallet alias hash.
    /// @param walletAddress Registered PKP wallet address.
    /// @return The registered derivation path, or 0 if not registered.
    function getWalletDerivation(
        uint256 apiKeyHash,
        address walletAddress
    ) public view returns (uint256) {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        uint256 resolvedMaster = s.allApiKeyHashesToMaster[apiKeyHash];
        if (resolvedMaster == 0) {
            revert AppStorage.AccountDoesNotExist(apiKeyHash);
        }
        return _getWalletDerivation(s, resolvedMaster, walletAddress);
    }

    /// @notice Return a wallet's derivation path along with the resolved master account
    ///         hash and evaluated block number.
    /// @dev Applies the exact same global first-owner and path-aliasing checks as
    ///      `getWalletDerivation`. Reverts with `AccountDoesNotExist` for unknown or
    ///      removed key hashes.
    /// @param apiKeyHash Account, usage-key, or admin-wallet alias hash.
    /// @param walletAddress Registered PKP wallet address.
    /// @return derivation The registered derivation path, or 0 if not registered.
    /// @return masterAccountHash The owning master account hash.
    /// @return blockNumber The block number at which the view was evaluated.
    function getWalletDerivationWithMeta(
        uint256 apiKeyHash,
        address walletAddress
    )
        public
        view
        returns (
            uint256 derivation,
            uint256 masterAccountHash,
            uint256 blockNumber
        )
    {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        masterAccountHash = s.allApiKeyHashesToMaster[apiKeyHash];
        if (masterAccountHash == 0) {
            revert AppStorage.AccountDoesNotExist(apiKeyHash);
        }
        derivation = _getWalletDerivation(s, masterAccountHash, walletAddress);
        blockNumber = block.number;
    }

    function _getWalletDerivation(
        AppStorage.AccountConfigStorage storage s,
        uint256 resolvedMaster,
        address walletAddress
    ) internal view returns (uint256) {
        AppStorage.Account storage account = s.accounts[resolvedMaster];
        uint256 derivation = account.pkpData[walletAddress].id;
        if (derivation == 0) {
            return 0;
        }
        // Cross-account hijack defense (#575). This view is the exact read the
        // node uses to resolve a derivation path before signing/decrypting, so
        // enforce the global first-owner binding HERE, not just at registration:
        // if the resolving (master) account is not the wallet's first owner,
        // the local pkpData entry is a stale pre-fix hijack registration —
        // fail closed instead of leaking the victim's path.
        //
        // Fail closed on an unbound wallet (owner == 0) too. Every live
        // deployment completed the one-time owner backfill (#575/#699) and
        // registerWalletDerivation has bound every wallet since, so a local
        // entry with no binding cannot be produced by any supported path. The
        // pre-migration fall-through that used to live here was a fail-open
        // branch; a deployment that never ran the backfill must redeploy
        // rather than rely on it.
        uint256 owner = s.pkpIdToOwnerMaster[walletAddress];
        if (owner != resolvedMaster) {
            revert AppStorage.InvalidRequest("PKP owned by another account");
        }
        // Path-aliasing defense (companion to the pkpId binding above). The pkpId
        // binding only protects the address label; the key is derived from the
        // path. If the resolving account is not the path's first owner, this is a
        // stale pre-fix aliasing registration pointing at someone else's key —
        // fail closed instead of releasing it. Same fail-closed rule for an
        // unbound path (owner == 0): the path backfill is complete everywhere.
        uint256 pathOwner = s.pathToOwnerMaster[derivation];
        if (pathOwner != resolvedMaster) {
            revert AppStorage.InvalidRequest("derivation path owned by another account");
        }
        return derivation;
    }

    /// @notice Return the master apiKeyHash that first registered a pkpId, or 0 if
    ///         the pkpId has never been registered.
    /// @dev The binding survives removeWalletDerivation by design; used to audit the
    ///      global first-owner rule.
    function getPkpOwnerMaster(address pkpId) public view returns (uint256) {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        return s.pkpIdToOwnerMaster[pkpId];
    }

    /// @notice Return the master apiKeyHash that first registered a derivationPath,
    ///         or 0 if the path has never been registered.
    /// @dev Companion to getPkpOwnerMaster. The binding survives
    ///      removeWalletDerivation by design; used to audit the path first-owner
    ///      rule.
    function getPathOwnerMaster(
        uint256 derivationPath
    ) public view returns (uint256) {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        return s.pathToOwnerMaster[derivationPath];
    }

    function listApiKeys(
        uint256 accountApiKeyHash,
        uint256 pageNumber,
        uint256 pageSize
    ) public view returns (UsageApiKeyReturn[] memory) {
        AppStorage.Account storage account = getReadOnlyAccount(
            accountApiKeyHash
        );
        uint256 totalLength = account.usageApiKeysList.length();
        (uint256 startIndex, uint256 pageLength) = getPageStartAndLength(
            totalLength,
            pageNumber,
            pageSize
        );
        UsageApiKeyReturn[] memory pageApiKeys = new UsageApiKeyReturn[](
            pageLength
        );
        for (uint256 i = 0; i < pageLength; i++) {
            uint256 usageApiKeyHash = account.usageApiKeysList.at(
                startIndex + i
            );
            pageApiKeys[i] = UsageApiKeyReturn(
                account.usageApiKeys[usageApiKeyHash].metadata,
                account.usageApiKeys[usageApiKeyHash].apiKeyHash,
                account.usageApiKeys[usageApiKeyHash].expiration,
                account.usageApiKeys[usageApiKeyHash].balance,
                account.usageApiKeys[usageApiKeyHash].executeInGroups.values(),
                account.usageApiKeys[usageApiKeyHash].createGroups,
                account.usageApiKeys[usageApiKeyHash].deleteGroups,
                account.usageApiKeys[usageApiKeyHash].createPKPs,
                account
                    .usageApiKeys[usageApiKeyHash]
                    .manageIPFSIdsInGroups
                    .values(),
                account.usageApiKeys[usageApiKeyHash].addPkpToGroups.values(),
                account
                    .usageApiKeys[usageApiKeyHash]
                    .removePkpFromGroups
                    .values()
            );
        }
        return pageApiKeys;
    }

    function listGroups(
        uint256 accountApiKeyHash,
        uint256 pageNumber,
        uint256 pageSize
    ) public view returns (AppStorage.Metadata[] memory) {
        AppStorage.Account storage account = getReadOnlyAccount(
            accountApiKeyHash
        );
        uint256 totalLength = account.groupList.length();
        (uint256 startIndex, uint256 pageLength) = getPageStartAndLength(
            totalLength,
            pageNumber,
            pageSize
        );
        AppStorage.Metadata[] memory pageMetadata = new AppStorage.Metadata[](
            pageLength
        );
        for (uint256 i = 0; i < pageLength; i++) {
            pageMetadata[i] = account
                .groups[account.groupList.at(startIndex + i)]
                .metadata;
        }
        return pageMetadata;
    }

    function listGroupContents(
        uint256 accountApiKeyHash,
        uint256 groupId
    ) public view returns (GroupReturn memory) {
        AppStorage.Account storage account = getReadOnlyAccount(
            accountApiKeyHash
        );

        GroupReturn memory groupReturn = GroupReturn(
            account.groups[groupId].metadata,
            account.groups[groupId].cidHash.values(),
            account.groups[groupId].pkpId.values()
        );
        return groupReturn;
    }

    function listPkps(
        uint256 accountApiKeyHash,
        uint256 pageNumber,
        uint256 pageSize
    ) public view returns (AppStorage.PkpData[] memory) {
        AppStorage.Account storage account = getReadOnlyAccount(
            accountApiKeyHash
        );
        (uint256 startIndex, uint256 pageLength) = getPageStartAndLength(
            account.pkpCount,
            pageNumber,
            pageSize
        );

        AppStorage.PkpData[] memory pagePkpData = new AppStorage.PkpData[](
            pageLength
        );
        for (uint256 i = 0; i < pageLength; i++) {
            address walletAddress = account.pkpIds[startIndex + i];
            pagePkpData[i].pkpId = walletAddress;
            pagePkpData[i].name = account.pkpData[walletAddress].name;
            pagePkpData[i].description = account
                .pkpData[walletAddress]
                .description;
        }
        return pagePkpData;
    }

    function listWalletsInGroup(
        uint256 accountApiKeyHash,
        uint256 groupId,
        uint256 pageNumber,
        uint256 pageSize
    ) public view returns (AppStorage.PkpData[] memory) {
        AppStorage.Account storage account = getReadOnlyAccount(
            accountApiKeyHash
        );
        AppStorage.Group storage group = account.groups[groupId];
        (uint256 startIndex, uint256 pageLength) = getPageStartAndLength(
            group.pkpId.length(),
            pageNumber,
            pageSize
        );
        AppStorage.PkpData[] memory pagePkpData = new AppStorage.PkpData[](
            pageLength
        );
        for (uint256 i = 0; i < pageLength; i++) {
            address walletAddress = group.pkpId.at(startIndex + i);
            pagePkpData[i].pkpId = walletAddress;
            pagePkpData[i].name = account.pkpData[walletAddress].name;
            pagePkpData[i].description = account
                .pkpData[walletAddress]
                .description;
        }
        return pagePkpData;
    }

    function listActions(
        uint256 accountApiKeyHash,
        uint256 pageNumber,
        uint256 pageSize
    ) public view returns (AppStorage.Metadata[] memory) {
        AppStorage.Account storage account = getReadOnlyAccount(
            accountApiKeyHash
        );
        (uint256 startIndex, uint256 pageLength) = getPageStartAndLength(
            account.actionHashesList.length(),
            pageNumber,
            pageSize
        );

        AppStorage.Metadata[] memory pageMetadata = new AppStorage.Metadata[](
            pageLength
        );

        for (uint256 i = 0; i < pageLength; i++) {
            pageMetadata[i] = account.actionMetadata[
                account.actionHashesList.at(startIndex + i)
            ];
        }
        return pageMetadata;
    }

    function listActionsInGroup(
        uint256 accountApiKeyHash,
        uint256 groupId,
        uint256 pageNumber,
        uint256 pageSize
    ) public view returns (AppStorage.Metadata[] memory) {
        AppStorage.Account storage account = getReadOnlyAccount(
            accountApiKeyHash
        );
        AppStorage.Group storage group = account.groups[groupId];
        uint256 totalLength = group.cidHash.length();
        (uint256 startIndex, uint256 pageLength) = getPageStartAndLength(
            totalLength,
            pageNumber,
            pageSize
        );

        AppStorage.Metadata[] memory pageMetadata = new AppStorage.Metadata[](
            pageLength
        );
        for (uint256 i = 0; i < pageLength; i++) {
            pageMetadata[i] = account.actionMetadata[
                group.cidHash.at(startIndex + i)
            ];
        }
        return pageMetadata;
    }

    function getPageStartAndLength(
        uint256 totalLength,
        uint256 pageNumber,
        uint256 pageSize
    ) internal pure returns (uint256, uint256) {
        if (pageSize > totalLength) {
            pageSize = totalLength;
            pageNumber = 0;
        }
        uint256 startIndex = pageNumber * pageSize;
        if (startIndex >= totalLength) {
            return (0, 0);
        }
        uint256 endIndex = startIndex + pageSize;
        if (endIndex > totalLength) endIndex = totalLength;
        return (startIndex, endIndex - startIndex);
    }

    // Internal function to get the account for a given api key hash and sender
    // @notice Reverts if the account does not exist or the sender is not allowed to access it
    // @notice The API Key, could be a usage or group API key
    // @param accountApiKeyHash The keccak256 hash of the account api key
    // @param sender The address of the sender
    // @return The account
    function getReadOnlyAccount(
        uint256 apiKeyHash
    ) internal view returns (AppStorage.Account storage) {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        uint256 masterAccountApiKeyHash = s.allApiKeyHashesToMaster[apiKeyHash];
        if (masterAccountApiKeyHash == 0) {
            revert AppStorage.AccountDoesNotExist(apiKeyHash);
        }
        AppStorage.Account storage account = s.accounts[
            masterAccountApiKeyHash
        ];
        return account;
    }

    /// @notice Returns true when a usage API key's on-chain expiration has passed.
    /// @dev The `expiration` field is stored on-chain and surfaced to users as a
    ///      real access-control deadline, so every authorization path must honor
    ///      it. An expiration of 0 is the "never expires" sentinel (a key created
    ///      without an explicit deadline); any non-zero value in the past
    ///      de-authorizes the key. Reads `block.timestamp`, so this must only be
    ///      called from view functions that already tolerate miner timestamp
    ///      drift (seconds-level, irrelevant at day-scale expirations).
    function _isExpired(
        AppStorage.UsageApiKey storage usageApiKey
    ) internal view returns (bool) {
        return
            usageApiKey.expiration != 0 &&
            block.timestamp >= usageApiKey.expiration;
    }

    /// @notice Authorize code execution; wildcard usage keys need no registered action/group.
    /// @dev PKP access is authorized separately by canUseWalletInAction.
    function canExecuteAction(
        uint256 apiKeyHash,
        uint256 cidHash
    ) public view returns (bool) {
        return canExecuteActionFast(apiKeyHash, cidHash);
    }

    function canUseWalletInAction(
        uint256 apiKeyHash,
        uint256 cidHash,
        address walletAddress
    ) public view returns (bool) {
        uint256[] memory groupIds = groupIdsForActionAndWallet(
            apiKeyHash,
            cidHash,
            walletAddress
        );
        return apiKeyCanExecuteForAnyGroup(apiKeyHash, groupIds);
    }

    function apiKeyCanExecuteForAnyGroup(
        uint256 apiKeyHash,
        uint256[] memory groupIds
    ) public view returns (bool) {
        AppStorage.Account storage account = getReadOnlyAccount(apiKeyHash);
        AppStorage.UsageApiKey storage usageApiKey = account.usageApiKeys[
            apiKeyHash
        ];

        // An expired usage key authorizes nothing, regardless of its scopes.
        if (_isExpired(usageApiKey)) {
            return false;
        }

        // Group 0 skips per-group grants, never the resource match. Wallet
        // callers resolve (CID, wallet) against this account's groups first.
        if (usageApiKey.executeInGroups.contains(0)) {
            return groupIds.length > 0;
        }

        for (uint256 i = 0; i < groupIds.length; i++) {
            if (usageApiKey.executeInGroups.contains(groupIds[i])) {
                return true;
            }
        }
        return false;
    }

    function groupIdsForAction(
        uint256 apiKeyHash,
        uint256 cidHash
    ) public view returns (uint256[] memory) {
        AppStorage.Account storage account = getReadOnlyAccount(apiKeyHash);
        uint256[] memory groupIds = new uint256[](account.groupList.length());
        uint256 groupCount = 0;
        for (uint256 i = 0; i < account.groupList.length(); i++) {
            AppStorage.Group storage group = account.groups[
                account.groupList.at(i)
            ];
            if (group.cidHash.contains(cidHash) || group.cidHash.contains(0)) {
                groupIds[groupCount] = account.groupList.at(i);
                groupCount++;
            }
        }
        uint256[] memory returnGroups = new uint256[](groupCount);
        for (uint256 i = 0; i < groupCount; i++) {
            returnGroups[i] = groupIds[i];
        }
        return returnGroups;
    }

    function groupIdsForActionAndWallet(
        uint256 apiKeyHash,
        uint256 cidHash,
        address walletAddress
    ) public view returns (uint256[] memory) {
        AppStorage.Account storage account = getReadOnlyAccount(apiKeyHash);
        uint256[] memory groupIds = new uint256[](account.groupList.length());
        uint256 groupCount = 0;
        for (uint256 i = 0; i < account.groupList.length(); i++) {
            AppStorage.Group storage group = account.groups[
                account.groupList.at(i)
            ];
            if (
                (group.cidHash.contains(cidHash) ||
                    group.cidHash.contains(0)) &&
                (group.pkpId.contains(walletAddress) ||
                    group.pkpId.contains(address(0)))
            ) {
                groupIds[groupCount] = account.groupList.at(i);
                groupCount++;
            }
        }
        uint256[] memory returnGroups = new uint256[](groupCount);
        for (uint256 i = 0; i < groupCount; i++) {
            returnGroups[i] = groupIds[i];
        }
        return returnGroups;
    }

    /// @notice Optimized single-pass canExecuteAction with early exit. No intermediate array.
    function canExecuteActionFast(
        uint256 apiKeyHash,
        uint256 cidHash
    ) public view returns (bool) {
        AppStorage.Account storage account = getReadOnlyAccount(apiKeyHash);
        AppStorage.UsageApiKey storage usageApiKey = account.usageApiKeys[
            apiKeyHash
        ];
        return _canExecuteAction(account, usageApiKey, cidHash);
    }

    /// @notice Atomic action-execution check returning the decision together with the
    ///         owning master account hash, calling key expiration, and evaluated block number.
    /// @dev Allows callers to bind cache invalidation to the master account and reject
    ///      lagging RPC reads in a single `eth_call` without `listApiKeys` pagination.
    /// @param apiKeyHash Calling API key hash (master or usage).
    /// @param cidHash Keccak256 hash of the Lit Action IPFS CID.
    /// @return allowed Whether `apiKeyHash` may execute `cidHash`.
    /// @return masterAccountHash The owning master account hash.
    /// @return expiration The calling usage key's Unix expiration timestamp (0 if never expires).
    /// @return blockNumber The block number at which the view was evaluated.
    function canExecuteActionWithMeta(
        uint256 apiKeyHash,
        uint256 cidHash
    )
        public
        view
        returns (
            bool allowed,
            uint256 masterAccountHash,
            uint256 expiration,
            uint256 blockNumber
        )
    {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        masterAccountHash = s.allApiKeyHashesToMaster[apiKeyHash];
        if (masterAccountHash == 0) {
            revert AppStorage.AccountDoesNotExist(apiKeyHash);
        }
        AppStorage.Account storage account = s.accounts[masterAccountHash];
        AppStorage.UsageApiKey storage usageApiKey = account.usageApiKeys[
            apiKeyHash
        ];
        expiration = usageApiKey.expiration;
        blockNumber = block.number;
        allowed = _canExecuteAction(account, usageApiKey, cidHash);
    }

    function _canExecuteAction(
        AppStorage.Account storage account,
        AppStorage.UsageApiKey storage usageApiKey,
        uint256 cidHash
    ) internal view returns (bool) {
        if (_isExpired(usageApiKey)) {
            return false; // expired key authorizes nothing
        }

        if (usageApiKey.executeInGroups.contains(0)) {
            return true; // wildcard: arbitrary code, even without a group
        }

        uint256 len = account.groupList.length();
        for (uint256 i = 0; i < len; i++) {
            uint256 groupId = account.groupList.at(i);
            AppStorage.Group storage group = account.groups[groupId];
            if (
                (group.cidHash.contains(cidHash) ||
                    group.cidHash.contains(0)) &&
                usageApiKey.executeInGroups.contains(groupId)
            ) {
                return true;
            }
        }
        return false;
    }

    /// @notice Optimized single-pass canUseWalletInAction with early exit. No intermediate array.
    function canUseWalletInActionFast(
        uint256 apiKeyHash,
        uint256 cidHash,
        address walletAddress
    ) public view returns (bool) {
        AppStorage.Account storage account = getReadOnlyAccount(apiKeyHash);
        AppStorage.UsageApiKey storage usageApiKey = account.usageApiKeys[
            apiKeyHash
        ];
        return
            _canUseWalletInAction(
                account,
                usageApiKey,
                cidHash,
                walletAddress
            );
    }

    /// @notice Atomic wallet-use check returning the decision together with the owning
    ///         master account hash, calling key expiration, and evaluated block number.
    /// @dev Mirrors `canUseWalletInActionFast` and lets callers enforce master-account
    ///      invalidation and block-watermark freshness in a single `eth_call`.
    ///      `blockNumber` uses EVM `block.number`, which matches RPC/receipt/log block
    ///      numbers on Base / OP Stack / standard EVM chains (not Arbitrum/Orbit where
    ///      `block.number` reflects the L1 parent chain).
    /// @param apiKeyHash Calling API key hash (master or usage).
    /// @param cidHash Keccak256 hash of the Lit Action IPFS CID.
    /// @param walletAddress PKP wallet address requested by the action.
    /// @return allowed Whether `apiKeyHash` may use `walletAddress` inside `cidHash`.
    /// @return masterAccountHash The owning master account hash.
    /// @return expiration The calling usage key's Unix expiration timestamp (0 if never expires).
    /// @return blockNumber The block number at which the view was evaluated.
    function canUseWalletInActionWithMeta(
        uint256 apiKeyHash,
        uint256 cidHash,
        address walletAddress
    )
        public
        view
        returns (
            bool allowed,
            uint256 masterAccountHash,
            uint256 expiration,
            uint256 blockNumber
        )
    {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        masterAccountHash = s.allApiKeyHashesToMaster[apiKeyHash];
        if (masterAccountHash == 0) {
            revert AppStorage.AccountDoesNotExist(apiKeyHash);
        }
        AppStorage.Account storage account = s.accounts[masterAccountHash];
        AppStorage.UsageApiKey storage usageApiKey = account.usageApiKeys[
            apiKeyHash
        ];
        expiration = usageApiKey.expiration;
        blockNumber = block.number;
        allowed = _canUseWalletInAction(
            account,
            usageApiKey,
            cidHash,
            walletAddress
        );
    }

    function _canUseWalletInAction(
        AppStorage.Account storage account,
        AppStorage.UsageApiKey storage usageApiKey,
        uint256 cidHash,
        address walletAddress
    ) internal view returns (bool) {
        if (_isExpired(usageApiKey)) {
            return false; // expired key authorizes nothing
        }

        // A wildcard execution grant does not bypass (CID, wallet) scoping.
        bool isWildcard = usageApiKey.executeInGroups.contains(0);

        uint256 len = account.groupList.length();
        for (uint256 i = 0; i < len; i++) {
            uint256 groupId = account.groupList.at(i);
            AppStorage.Group storage group = account.groups[groupId];
            if (
                (group.cidHash.contains(cidHash) ||
                    group.cidHash.contains(0)) &&
                (group.pkpId.contains(walletAddress) ||
                    group.pkpId.contains(address(0))) &&
                (isWildcard || usageApiKey.executeInGroups.contains(groupId))
            ) {
                return true;
            }
        }
        return false;
    }

    /// @notice Combined check: returns (canExecute, canUseWallet) in a single pass.
    ///         Use this from Rust to replace 2 sequential RPC calls with 1.
    ///         Note: canUseWallet implies canExecute in this model.
    function canExecuteActionAndUseWallet(
        uint256 apiKeyHash,
        uint256 cidHash,
        address walletAddress
    ) public view returns (bool canExecute, bool canUseWallet) {
        AppStorage.Account storage account = getReadOnlyAccount(apiKeyHash);
        AppStorage.UsageApiKey storage usageApiKey = account.usageApiKeys[
            apiKeyHash
        ];
        return
            _canExecuteActionAndUseWallet(
                account,
                usageApiKey,
                cidHash,
                walletAddress
            );
    }

    /// @notice Combined action-execution and wallet-use check returning both decisions
    ///         together with the owning master account hash, calling key expiration, and
    ///         evaluated block number.
    /// @param apiKeyHash Calling API key hash (master or usage).
    /// @param cidHash Keccak256 hash of the Lit Action IPFS CID.
    /// @param walletAddress PKP wallet address requested by the action.
    /// @return canExecute Whether `apiKeyHash` may execute `cidHash`.
    /// @return canUseWallet Whether `apiKeyHash` may use `walletAddress` inside `cidHash`.
    /// @return masterAccountHash The owning master account hash.
    /// @return expiration The calling usage key's Unix expiration timestamp (0 if never expires).
    /// @return blockNumber The block number at which the view was evaluated.
    function canExecuteActionAndUseWalletWithMeta(
        uint256 apiKeyHash,
        uint256 cidHash,
        address walletAddress
    )
        public
        view
        returns (
            bool canExecute,
            bool canUseWallet,
            uint256 masterAccountHash,
            uint256 expiration,
            uint256 blockNumber
        )
    {
        AppStorage.AccountConfigStorage storage s = AppStorage.getStorage();
        masterAccountHash = s.allApiKeyHashesToMaster[apiKeyHash];
        if (masterAccountHash == 0) {
            revert AppStorage.AccountDoesNotExist(apiKeyHash);
        }
        AppStorage.Account storage account = s.accounts[masterAccountHash];
        AppStorage.UsageApiKey storage usageApiKey = account.usageApiKeys[
            apiKeyHash
        ];
        expiration = usageApiKey.expiration;
        blockNumber = block.number;
        (canExecute, canUseWallet) = _canExecuteActionAndUseWallet(
            account,
            usageApiKey,
            cidHash,
            walletAddress
        );
    }

    function _canExecuteActionAndUseWallet(
        AppStorage.Account storage account,
        AppStorage.UsageApiKey storage usageApiKey,
        uint256 cidHash,
        address walletAddress
    ) internal view returns (bool canExecute, bool canUseWallet) {
        if (_isExpired(usageApiKey)) {
            return (false, false); // expired key authorizes nothing
        }

        bool isWildcard = usageApiKey.executeInGroups.contains(0);
        // Execution may succeed without a group, but wallet use still needs a
        // matching (CID, wallet) group in the key's own account.
        canExecute = isWildcard;

        uint256 len = account.groupList.length();
        for (uint256 i = 0; i < len; i++) {
            if (canExecute && canUseWallet) break; // early exit once both resolved

            uint256 groupId = account.groupList.at(i);
            AppStorage.Group storage group = account.groups[groupId];

            bool cidMatch = group.cidHash.contains(cidHash) ||
                group.cidHash.contains(0);
            if (!cidMatch) continue;

            bool groupPermitted = isWildcard ||
                usageApiKey.executeInGroups.contains(groupId);
            if (!groupPermitted) continue;

            canExecute = true;

            if (!canUseWallet) {
                if (
                    group.pkpId.contains(walletAddress) ||
                    group.pkpId.contains(address(0))
                ) {
                    canUseWallet = true;
                }
            }
        }
    }
}
