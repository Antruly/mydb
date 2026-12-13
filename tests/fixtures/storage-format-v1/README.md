# First-release persistent-format corpus

These binary files are embedded in the Rust test executables and compared with
the current encoders. They are test-only data and are not read by the database
at runtime. Archived test binaries retain the expected bytes without requiring
source-tree access at runtime.

The corpus covers root admission, classic heap/index/LOB pages, all ten B-tree
leaf and internal key layouts, spatial/vector/Zone Map pages, row values and
codec descriptors, WAL and undo segment/frame envelopes, vector state, checked
metadata and persisted SQL/graph views. WAL records include COPY file
publication, a dictionary page delta, a Zstd full-page image and XA PREPARE. The existing decoder, DDL, crash-recovery, backup and
replication regression suites exercise the associated semantic contracts and
error paths.

Page ownership is fixed to sixteen `0xa5` bytes and the page LSN to 17 where
applicable, with explicit physical page numbers. Segment/control samples use
that fixed storage UUID; no timestamps, host paths, native padding or randomized
hash order belong in these fixtures. Pages retain the standard 16 KiB size and
IEEE CRC32. Scalars use little-endian encoding; byte order and codec IDs are
part of the contract. `SHA256SUMS` records the fixture checksums.

`collation-v4-control.bin`, `collation-v5-control.bin` and
`collation-v6-control.bin` preserve earlier development fingerprints. They must
be rejected before recovery. Current version 7 combines JSON_UNQUOTE/`->>`
result derivation with exact mainstream native/ASCII weights and virtual
PAD SPACE ordering, including functional keys and partial-index membership.

The current control file records catalog 80. The previous control fixture,
`catalog-v79-control.bin`, predates functional key evaluation settings.
The `catalog-v77-control.bin` and `catalog-v78-control.bin` fixtures
cover older FULLTEXT counter keys or posting formats. All three must be
rejected before recovery. Graph and collation samples
also carry catalog 77. Their tests exercise both the original bytes and a
test-only copy with the current catalog field and a corrected CRC, so the
fingerprint check remains independently covered.

Run the following on each supported architecture to check the frozen bytes
and verify architecture-independent encoding:

```bash
cargo nextest run -E 'test(release_format) | test(zone_map_page_header_golden_and_standard_lsn)'
```

To propose a deliberate format revision, run those tests with
`WB_FORMAT_GOLDEN_OUTPUT=/tmp/mydb/format-candidates`, inspect the byte
changes alongside the canonical version constants and format documentation,
then explicitly replace the approved fixture files. Ordinary tests never
rewrite the references. A mismatch is not a reason to regenerate them without
a format review.

`scripts/fuzz_storage_formats.sh` seeds the persistence-decoder fuzzer from
these fixtures and keeps generated data under `/tmp/mydb`.
