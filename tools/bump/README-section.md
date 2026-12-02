## Moving to a new subtensor release

This crate links subtensor's own runtime at one pinned commit. We never patch subtensor's code;
moving to a new release changes only that pin and what follows from it. One command does it:

    tools/bump.sh <subtensor commit> [--src <local subtensor clone>] [--offline]

It stops at the first problem, with one line saying what to check, and then puts Cargo.toml and
Cargo.lock back exactly as they were: a failed bump leaves the repository as it found it. In order, it:
1. reads subtensor's Cargo.toml, Cargo.lock and storage declarations at that commit;
2. checks every storage item we read against its declaration, and stops if one changed, before
   any file of ours is touched (items of System, Balances and Scheduler, whose source is in
   polkadot-sdk, are listed as unchecked for a person to look at);
3. rewrites our Cargo.toml: the subtensor pin, the polkadot-sdk pin and the [patch] tables all
   follow subtensor's own, and patch entries our build does not use are left out;
4. rebuilds Cargo.lock from subtensor's Cargo.lock, so every crate we share stays at its version;
5. builds in the pinned Rust image and runs the unit tests, the offline suites and the golden
   pairs (two recorded blocks that the replay must reproduce bit for bit);
6. prints a summary of what changed and what is left for a person to do.

On the current commit it changes nothing: Cargo.toml, Cargo.lock and the decls stay byte-equal.
tests/test_bump.py tests the tools with no network. When the runtime's spec_version changes, the
old golden pairs no longer apply. The bump then prints the lines that name the old version
(review them first) and one command that records and pins a new pair from your own node, two
blocks of light reads, with the decls the bump re-derived. That command has no default node:

    tools/bump/record-golden.sh --url <your node> --block <B> --bin target/release/dtaostats-native-s3 --decls-from target/bump/<commit>/decls/tests/fixtures/golden1
