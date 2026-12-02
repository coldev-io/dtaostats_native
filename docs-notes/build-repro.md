# Build reproducibility

The same source gives the same bytes; a test-only change leaves every loaded section equal and changes only symbol-name suffixes.

Evidence, 2026-12-02. All builds used the pinned rust image, ran offline, and used this repo's release profile.

- **Same tree, built twice.** Commit 2ae6e47cb395 was built at 16:06Z and again at 16:41Z (the second time with the current build script). The two binaries are byte-equal, sha12 1d42db175bf5 both times.
- **A test-only change.** Commit faf39449da39 changes only the tests module of src/sim.rs. Its binary (sha12 50cd723b3fe3) has the same size and the same 34 sections as the first.
  - 32 of the 34 sections are byte-equal, among them .text, .rodata and .data.
  - Only .symtab and .strtab differ, and each keeps its size. In them, 41 local symbols of one codegen unit carry a different ".llvm.<number>" suffix. LLVM derives that number from the unit's module when it promotes local symbols. The symbol names, addresses and code are unchanged.
- **Stripped copies.** With the symbol tables removed (objcopy --strip-all), the two binaries are byte-equal, sha12 df8bb692a710.

How to compare two builds:
1. Compare the files with cmp.
2. If they differ, compare them section by section: one hash per section, at the offsets readelf -S gives. Or compare stripped copies.
3. A difference only in .symtab and .strtab is the suffix effect above, not a change in the program.
