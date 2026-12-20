// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

/// One active reader per encrypted file-key envelope. The publisher controls
/// assignment, signer replacement and revocation (address(0)).
contract FileLicense {
    struct License {
        address signer;
        uint64 revision;
    }

    /// A multisig can rotate its members while keeping this publisher address.
    address public immutable publisher;
    mapping(bytes32 fileId => License) public licenses;

    event SignerChanged(bytes32 indexed fileId, address indexed signer, uint64 revision);

    constructor(address publisher_) {
        require(publisher_ != address(0), "zero publisher");
        publisher = publisher_;
    }

    function setSigner(bytes32 fileId, address signer) external {
        require(msg.sender == publisher, "publisher only");
        License storage license = licenses[fileId];
        license.signer = signer;
        // Reinstating a signer must not revive their old authorizations.
        license.revision++;
        emit SignerChanged(fileId, signer, license.revision);
    }
}
