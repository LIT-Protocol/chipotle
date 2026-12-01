# ipfs-hasher 0.13.0 finalization fix

MIT-licensed implementation based on [ipfs-hasher 0.13.0](https://crates.io/crates/ipfs-hasher/0.13.0), authored by Wilfried Kopp.

The upstream wrapper discards blocks produced by `FileAdder::push` and unwraps
`finish().last()`. `finish` can be empty when a complete root was already emitted
by `push`, notably for a 262144-byte file. Retain the last CID from both stages.
The underlying UnixFS algorithm and parameters are unchanged.

The API server, Actions, and Core Cargo roots patch this dependency to this
directory. Before removing the patch, verify boundary and multichunk inputs
against independent UnixFS vectors.
