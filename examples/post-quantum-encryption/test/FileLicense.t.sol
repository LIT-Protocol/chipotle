// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

import {FileLicense} from "../licensed-file/FileLicense.sol";

contract LicenseFactory {
    function deploy(address publisher) external returns (FileLicense) {
        return new FileLicense(publisher);
    }

    function assign(FileLicense registry, bytes32 fileId, address signer) external {
        registry.setSigner(fileId, signer);
    }
}

contract FileLicenseTest {
    bytes32 constant FILE_ID = keccak256("test file");

    function testDirectAssignmentAndRevocation() external {
        FileLicense registry = new FileLicense(address(this));
        registry.setSigner(FILE_ID, address(1));
        registry.setSigner(FILE_ID, address(0));
        (address signer, uint64 revision) = registry.licenses(FILE_ID);
        require(signer == address(0) && revision == 2, "revocation failed");
    }

    function testRepeatAssignmentAdvancesRevision(bytes32 fileId, address reader) external {
        FileLicense registry = new FileLicense(address(this));
        registry.setSigner(fileId, reader);
        registry.setSigner(fileId, reader);
        (address signer, uint64 revision) = registry.licenses(fileId);
        require(signer == reader && revision == 2, "stale approval");
    }

    function testFactoryDoesNotBecomePublisher() external {
        LicenseFactory factory = new LicenseFactory();
        FileLicense registry = factory.deploy(address(this));
        require(registry.publisher() == address(this), "wrong publisher");
        registry.setSigner(FILE_ID, address(1));
        try factory.assign(registry, FILE_ID, address(2)) {
            revert("factory could change signer");
        } catch Error(string memory reason) {
            require(keccak256(bytes(reason)) == keccak256("publisher only"));
        }
        (address signer, uint64 revision) = registry.licenses(FILE_ID);
        require(signer == address(1) && revision == 1, "unexpected change");
    }

    function testRejectZeroPublisher() external {
        try new FileLicense(address(0)) {
            revert("accepted zero publisher");
        } catch Error(string memory reason) {
            require(keccak256(bytes(reason)) == keccak256("zero publisher"));
        }
    }
}
