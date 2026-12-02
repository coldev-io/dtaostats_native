## Moving to a new subtensor release

This crate links subtensor's own runtime at one pinned commit. We never patch subtensor's code;
moving to a new release changes only that pin and what follows from it. One command does it:

    tools/bump.sh <subtensor commit> [--src <local subtensor clone>] [--offline]

It stops at the first problem with one line saying what to check, and puts Cargo.toml and
Cargo.lock back byte for byte: a failed bump leaves the repository as it was. Ctrl-C stops it at
once; a TERM sent to its shell alone first waits for the running cargo container to end. It:
1. reads subtensor's Cargo.toml, Cargo.lock and storage declarations at that commit;
2. checks every storage item we read against its declaration before touching any file, and stops
   if one changed (System, Balances and Scheduler items, from polkadot-sdk, are listed unchecked);
3. rewrites our Cargo.toml: the subtensor pin, the polkadot-sdk pin and the [patch] tables all
   follow subtensor's own, and patch entries our build does not use are left out;
4. rebuilds Cargo.lock from subtensor's Cargo.lock, so every crate we share stays at its version;
5. builds in the pinned Rust image, runs the unit tests, the offline suites and the golden pairs
   (two recorded blocks the replay must reproduce bit for bit), and prints what is left to do.

On the current commit it changes nothing: Cargo.toml, Cargo.lock and the decls stay byte-equal.
When spec_version changes, the old golden pairs no longer apply: the bump prints the lines that
name the old version (review them first) and one command that records and pins a new pair from
your own node (two blocks of light reads), with the decls it re-derived. It has no default node:

    tools/bump/record-golden.sh --url <your node> --block <B> --bin target/release/dtaostats-native-s3 --decls-from target/bump/<commit>/decls/tests/fixtures/golden1
