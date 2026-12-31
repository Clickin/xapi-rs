# Codec performance on Apple M4

## Scope and reproduction

The starting HEAD was `1e41d847a2b4ca53dec8c36cc62c0cc8ea678bbe` (workspace
version 0.4.1). The detached baseline worktree was kept at that commit. The
working directory already contained a change to propagate explicit derive
column sizes. Commit `070be7d` isolates it. Compared with clean HEAD, that
change can affect output for a DTO with an explicit size, for example 255
instead of the default STRING size 32. It has no effect on the measured
fixtures, which omit size overrides. No performance change alters that policy.
The runtime measured here ends at `0ca0bdf`.

The final measurements used macOS 27.3 (26C62), Apple M4, 10 CPUs, 16 GiB,
aarch64-apple-darwin, stable rustc 1.101.0 (4fe83d837), LLVM 23.1.8 and
Cargo 1.101.0. The installed stable compiler changed during development.
Both sides were rebuilt and measured on 1.101.0. Cargo's default optimized
bench profile and the committed lockfile were used. The core benches use
default features. The supplemental HTTP bench enables Tokio.

Run from the repository root with the locked dependencies cached and the
baseline commit available locally.

```sh
cargo fetch --locked
./benchmarks/run.sh
```

The script extracts the baseline into a temporary directory, copies only
the benchmark sources and core manifest, runs both versions sequentially,
checks the compiler and compares all 17 generated wire files with `diff`.
It writes CSVs under `target/measurements`. The reference results are in
[baseline](../benchmarks/baseline/) and [optimized](../benchmarks/optimized/).
The original `codec` and `blob` benches remain available.

## Measurement definitions

- `throughput` times uninstrumented operations, including dropping the result.
  Each median and lower/upper quartile comes from 11 calibrated batches,
  targeting 3 ms per batch with at least one operation. `startup,slice`
  records the first codec call in the process using embedded XML, followed
  by a 300 ms warm-up. Other `first_ns` entries are first timed calls after
  fixture validation. Only the startup entry measures a cold codec. It is
  a single observation per executable, sensitive to scheduling and page faults.
- `allocations` runs separately on one thread. Its counting GlobalAlloc
  forwards to System. Only the benchmark requires new unsafe code.
  Allocation calls exclude reallocations. Allocated bytes include the full
  requested size of each successful reallocation. Peak live bytes measure
  the maximum increase in requested live storage over the starting level,
  treating realloc as replacement. Retained bytes measure the signed delta
  after dropping the result. These counts exclude allocator overhead, RSS,
  and capacity held before the operation. A reused destination is cleared
  between operations. The additional `buffers` run starts its String empty
  to expose the initial retained capacity.
- Synthetic fixtures, schema access, file I/O and byte comparisons run
  outside measured sections. XML uses XPLATFORM except the Nexacro vehicle
  fixture. The visit case includes two rows across res and metadata, seven
  visit columns, Korean, entities, CDATA, date, decimal, explicit null and
  missing. The error case has empty res and one metadata row. MiB/s counts
  input bytes for decoding and roundtrip, output bytes for encoding. Rate
  changes use baseline median time divided by optimized median time minus one.
- The five-column series covers 10 to 100,000 rows plus the single request.
  Other shapes exercise 2, 3, 7, 20 and 50 columns, lengths 23, 24, 32,
  128 and 1024, and a 1 MiB BLOB. Results describe this machine and these
  fixtures. CPU time, RSS and production latency were not sampled.

## Measured results

Across the six business fixtures, typed slice decoding cut allocation calls
by 66.7–74.2% and increased warm throughput by 39.5–45.8%. Typed XML
encoding to Vec cut allocation calls by 80.4–98.0%. At 100,000 rows,
slice throughput rose from 1.12 to 1.49 million rows/s and 164.65 to
218.58 MiB/s. Encoding rose from 3.90 to 13.03 million rows/s and
572.09 to 1,913.48 MiB/s. The output still needs one allocation and
one reallocation at that size.

Each arrow goes from clean HEAD to the optimized build. Times are warm
medians. Throughput changes use unrounded timings.

| Fixture | Operation | Allocations/op | Fewer allocations | ns/op | Throughput change |
|---|---|---:|---:|---:|---:|
| request2 | slice | 30 → 10 | 66.7% | 1,588 → 1,112 | +42.8% |
| request2 | vec | 24 → 1 | 95.8% | 584 → 106 | +450.5% |
| request3 | slice | 38 → 12 | 68.4% | 2,007 → 1,416 | +41.7% |
| request3 | vec | 32 → 1 | 96.9% | 736 → 153 | +382.8% |
| request5 | slice | 54 → 16 | 70.4% | 2,804 → 2,010 | +39.5% |
| request5 | vec | 49 → 1 | 98.0% | 1,128 → 246 | +358.1% |
| vehicle | slice | 37 → 12 | 67.6% | 1,984 → 1,360 | +45.8% |
| vehicle | vec | 32 → 1 | 96.9% | 742 → 157 | +373.3% |
| visit | slice | 120 → 31 | 74.2% | 6,225 → 4,315 | +44.3% |
| visit | reader | 120 → 33 | 72.5% | 6,170 → 5,009 | +23.2% |
| visit | dynamic_decode | 140 → 65 | 53.6% | 6,286 → 5,284 | +19.0% |
| visit | vec | 112 → 22 | 80.4% | 2,514 → 1,024 | +145.4% |
| visit | writer | 112 → 23 | 79.5% | 2,518 → 1,047 | +140.5% |
| visit | reuse | 111 → 22 | 80.2% | 2,479 → 1,015 | +144.3% |
| visit | dynamic_encode | 70 → 20 | 71.4% | 1,898 → 1,214 | +56.4% |
| visit | roundtrip | 232 → 53 | 77.2% | 9,618 → 5,485 | +75.4% |
| error | slice | 92 → 25 | 72.8% | 4,708 → 3,354 | +40.4% |
| error | vec | 91 → 14 | 84.6% | 1,929 → 592 | +225.9% |
| rows10 | slice | 198 → 61 | 69.2% | 11,695 → 8,602 | +36.0% |
| rows10 | vec | 148 → 1 | 99.3% | 4,580 → 1,750 | +161.7% |
| rows100 | slice | 1,638 → 511 | 68.8% | 94,401 → 71,754 | +31.6% |
| rows100 | vec | 1,138 → 1 | 99.9% | 36,430 → 16,130 | +125.9% |
| rows1000 | slice | 16,038 → 5,011 | 68.8% | 885,458 → 728,094 | +21.6% |
| rows1000 | vec | 11,038 → 1 | >99.9% | 443,202 → 178,172 | +148.7% |
| rows10000 | slice | 160,038 → 50,011 | 68.8% | 8,883,166 → 6,849,375 | +29.7% |
| rows10000 | vec | 110,038 → 1 | >99.9% | 2,445,083 → 760,264 | +221.6% |
| rows100000 | slice | 1,600,038 → 500,011 | 68.8% | 89,200,250 → 67,191,791 | +32.8% |
| rows100000 | reader | 1,600,038 → 500,013 | 68.7% | 88,322,791 → 72,334,167 | +22.1% |
| rows100000 | dynamic_decode | 1,600,046 → 1,100,020 | 31.3% | 84,642,792 → 79,726,125 | +6.2% |
| rows100000 | vec | 1,100,038 → 1 | >99.9% | 25,672,667 → 7,675,542 | +234.5% |
| rows100000 | writer | 1,100,038 → 2 | >99.9% | 25,982,375 → 8,016,000 | +224.1% |
| rows100000 | reuse | 1,100,037 → 1 | >99.9% | 26,270,958 → 8,012,875 | +227.9% |
| rows100000 | dynamic_encode | 29 → 4 | 86.2% | 10,701,625 → 9,743,958 | +9.8% |
| rows100000 | roundtrip | 2,700,076 → 500,012 | 81.5% | 115,722,208 → 74,375,333 | +55.6% |
| wide20 | slice | 6,213 → 2,026 | 67.4% | 347,557 → 291,317 | +19.3% |
| wide20 | vec | 4,230 → 1 | >99.9% | 413,196 → 219,021 | +88.7% |
| wide50 | slice | 1,773 → 556 | 68.6% | 161,762 → 123,962 | +30.5% |
| wide50 | vec | 1,321 → 1 | 99.9% | 704,886 → 372,828 | +89.1% |
| blob | slice | 22 → 8 | 63.6% | 1,038,854 → 895,250 | +16.0% |
| blob | vec | 17 → 1 | 94.1% | 2,011,708 → 246,361 | +716.6% |
| json | slice | 13,104 → 13,104 | 0.0% | 626,573 → 609,675 | +2.8% |
| json | vec | 12,044 → 12,044 | 0.0% | 353,974 → 339,599 | +4.2% |
| ssv | slice | 16,015 → 16,015 | 0.0% | 305,194 → 280,763 | +8.7% |
| ssv | vec | 11,043 → 11,043 | 0.0% | 209,521 → 202,813 | +3.3% |
| binary | slice | 16,016 → 16,016 | 0.0% | 279,463 → 285,325 | -2.1% |
| binary | vec | 12,030 → 12,030 | 0.0% | 287,842 → 278,192 | +3.5% |

| Fixture | Operation | Reallocations/op | Allocated bytes/op | Peak live bytes |
|---|---|---:|---:|---:|
| visit | slice | 10 → 6 | 13,705 → 1,971 | 9,590 → 1,581 |
| visit | vec | 7 → 3 | 7,592 → 3,849 | 5,308 → 2,048 |
| rows100000 | slice | 100,022 → 20 | 135,166,618 → 35,457,728 | 19,737,721 → 19,729,256 |
| rows100000 | vec | 35 → 1 | 116,156,050 → 16,400,633 | 81,028,663 → 16,400,121 |
| blob | slice | 16 → 4 | 6,572,035 → 2,447,193 | 3,468,613 → 1,398,337 |
| blob | vec | 15 → 1 | 7,319,602 → 1,398,954 | 4,184,798 → 1,398,442 |
| json | slice | 1,009 → 10 | 969,315 → 577,707 | 159,324 → 158,988 |
| ssv | slice | 1,017 → 18 | 1,087,838 → 696,230 | 684,160 → 516,328 |
| binary | slice | 18 → 18 | 696,106 → 696,106 | 516,362 → 516,362 |

All common warm cases returned to their starting live byte count after drop. The 100,000-row slice peak barely moves because the result
owns all the returned strings. The allocator saw about 16.0 allocations per
row before and 5.0 after. The first request took 516,583 ns at baseline and
569,416 ns after optimization. This cold observation was slower. A shorter
initial run also showed inconsistent timing for the first small fixture,
which prompted the same explicit warm-up on both sides. No warm business
fixture regressed. A cold-start improvement is unproven.

The 20% throughput hypothesis did not hold for every path. The two-column
reader improved 11.6% and still has reader setup and event copying. The
20-column slice improved 19.3% and BLOB slice decoding improved 16.0%.
Base64 decoding and payload copies remain. Named dynamic results still
require owned IDs. Dynamic XML encoding at 10,000 rows was 1.3% slower.
The other decreases were SSV dynamic encoding (4.2%) and binary slice,
reader, dynamic decode and roundtrip (2.1%, 2.9%, 4.6% and 1.1%).
Binary allocation counts and its parser were unchanged. These are observed
differences from a single host. Their causes were not established.


## Design and remaining costs

- XML slices use quick-xml's borrowed events. Stream readers retain a bounded
  reader and a reusable event buffer. Both use the same validation loop.
  Attribute values borrow only within the event. Up to four attribute names
  are checked on the stack, with the checked iterator replayed for duplicate
  names and larger tags. Predefined entities use static replacements and
  line endings normalize while appending.
- A derived plain dataset prepares its static field sequence and a decoder
  callback at dataset start. Declared columns and constant columns are still
  validated. Only BLOB needs wire-specific preprocessing. With no BLOB
  candidates, the decoder avoids metadata lookup per cell. A matching prefix
  feeds reusable value slots, with no allocated cell IDs. A mismatch restores
  those names for ordinary dispatch, preserving duplicate, missing, reordered
  and unknown-column handling. Tracked and dynamic rows keep named storage.
  All scratch storage is document-local.
- The ordered path moves owned strings, dates and decimal lexicals into the
  DTO. Numbers and booleans still use a temporary lexical String. A value
  can span multiple events, and buffering until row end preserves validation
  order and custom field conversion. Per-cell conversion before the end of
  the row was deferred. Five returned Strings account for essentially all
  remaining allocations per row in the large typed series. Dynamic documents
  also own IDs and row vectors.
- Plain derived XML encoding uses the static schema, borrowed text and direct
  Base64 emission. The existing encode_stream sink takes owned RawRows and
  emits rows in input order, so it would still allocate and would require
  buffering for deleted rows. Tracked and constant datasets, manual rows
  and roots with parameters after datasets use the existing raw path.
  The fast path still builds parameter values. Java numeric and date
  conversion may allocate. Scalar conversion errors retain priority over
  XML validation errors.
- `to_vec` transfers the String allocation to the result. `to_writer`
  stages XML before calling write_all to preserve zero output on conversion
  errors. An I/O error can still leave a partial write. For repeated calls,
  clear a String and call `driver::encode_xml_into(&mut text, &dto, true)`.
  It appends and restores the prior length on error. The boolean selects
  XPLATFORM when true and Nexacro when false. `driver::stream_xml` opts into
  partial output on late errors, emitting batches after complete rows reach
  8 KiB. A large row can exceed the threshold. Fallback datasets buffer the
  document. The caller controls flushing.
- JSON retains its duplicate-key and depth checks. SSV and PlatformBinary
  still materialize named dynamic rows before typed conversion. JSON and
  SSV size the next row from the previous actual width, capped at 64 slots
  to limit excess capacity on sparse inputs. Binary already reads the cell count and reserves against the declared schema. Public raw
  documents require owned strings. Shared scalar improvements apply where
  the input is owned. No runtime dependency, pool, FFI or feature was added.

## HTTP and small-string experiments

The supplemental [paths](../benchmarks/optimized/paths.csv) bench uses
11 batches on the optimized version. Only APIs present in both versions
appear in the paired codec comparisons.

| Five-column case | One row | 10,000 rows |
|---|---:|---:|
| Reused String | 191 ns | 0.756 ms |
| Buffered writer | 265 ns, 1 write | 0.776 ms, 1 write |
| Batched writer | 221 ns, 1 write | 0.788 ms, 186 writes |
| HTTP inline | 2.08 µs | 6.61 ms |
| HTTP Tokio bridge | 6.29 µs | 7.17 ms |

The writer was an in-memory destination with reusable capacity. The HTTP
input was already resident, with an Arc-backed cursor for the async case.
The async measurement includes task scheduling and the bridge. In the
separate two-column [buffer counts](../benchmarks/optimized/buffers.csv),
reusing the String required zero further allocations after retaining 424
bytes for one row or 800,121 bytes for 10,000 rows. The batched writer
needed 16,384 peak additional bytes at 10,000 rows.

A five-key microbenchmark measured 6.17 ns for a literal match, 21.58 ns
for checking the ordered sequence and 52.51 ns for prebuilt HashMap lookups.
These operations have different results. The reason to use ordered slots
is avoiding ID ownership and a second dispatch. The generated match handles
fallback. A separate 23-byte inline storage experiment took 3.69 ns to
construct, versus 11.57 ns for an owned copy and 0.74 ns for a borrow.
At 24 bytes it fell back to heap storage and took 11.34 ns against 10.40 ns
for the owned copy. This tests a simple inline representation. No external
small-string crate was evaluated or added. Public DTO strings must still
be owned.

Use `decode_response_slice` on a small body already in memory. It runs
synchronously. Strict mode and nondefault limits retain the reader path.
For large bodies use `decode_response` with a reader or the Tokio streaming
API. The async path validates status and headers before scheduling work,
then reads through SyncIoBridge on demand. Blocking worker saturation can
queue requests. Bound concurrency at the caller. A timeout signals the
cancellation flag and returns to the caller. It cannot interrupt an already
pending read or CPU work. Configure a transport deadline as well. No network
load or worker saturation test was run.

## Compatibility checks

The baseline and optimized release adapters produced byte-identical runner
JSON for all 1,465 cases at xapi-conformance
`136b5c79b93c24f6a345d4590004252b717f2d55`. All 928 decode, 494 encode and
43 roundtrip cases passed. The runner report SHA-256 was
`a54a4d5d719f667af57326f5a9fe132809bc2c4f5cc2b575b470d70c3c3f5c6d`.
Driver vectors and the existing exact XML tests were used unchanged.
The comparison covers the checked-in Java expectations. The commercial
drivers were not rerun for every synthetic fixture.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo test-serial
cargo test --release -p xplatform-dataset --all-features --lib large_blob_round_trip_for_rss_profile -- --ignored
for features in '' zlib; do
  cargo build -p xplatform-dataset --no-default-features --features "$features"
  cargo test -p xplatform-dataset --no-default-features --features "$features" --test dynamic_wire
done
cargo test -p xplatform-dataset --features zlib
cargo test -p xapi-http --features tokio
cargo test -p xapi-http --features zlib
cargo doc --workspace --all-features --no-deps
cargo build --release --locked -p xapi-http --features zlib --bin xapi-conformance
(cd ../xapi-conformance && go build -o /tmp/xapi-go-runner ./cmd/xapi-runner)
/tmp/xapi-go-runner -suite all -vectors ../xapi-conformance/vectors \
  -command 'target/release/xapi-conformance stdio' -json /tmp/xapi-report.json
```

The serial workspace suite passed 71 tests at baseline and 79 after the
changes. The ignored 32 MiB BLOB test also passed when run explicitly in
release mode. The no-derive builds use the dedicated dynamic integration
test because the existing DTO and compile-fail suites require derive.

## 0.4.3 non-XML follow-up

Apple M4, rustc 1.101.0, same release benches as above, 1,000 rows.
Each pair compares 407d645 to 0.4.3. Calls exclude reallocations.

| Operation | Warm allocations/op | Median µs/op |
| --- | ---: | ---: |
| JSON slice | 13,104 → 12,104 | 599.15 → 618.74 |
| JSON typed Vec | 12,044 → 11,043 | 333.96 → 329.26 |
| JSON dynamic encode | 1,035 → 35 | 190.87 → 184.85 |
| SSV typed Vec | 11,043 → 11,033 | 202.39 → 205.40 |
| Binary dynamic encode | 1,021 → 21 | 133.89 → 61.71 |

Borrowing JSON row types saves one small allocation per row. Reusing the
field list and returning the encoded buffer directly reduced typed JSON
allocation from 1,087,745 to 689,760 B/op. Typed paths still build the raw
document. Binary block reuse cut reallocations from 3,014 to 14.
JSON slice and SSV Vec were slower in this run. The unchanged SSV slice
also moved from 277 to 296 µs, so small timing changes need isolated retests.
All 17 wire samples and the full conformance report matched the baseline.
