# Verification record

The source checks ran on the machine that made the original runs. The figure checks ran on a laptop. Raw build logs are not included because they record machine paths. The result files are in the subdirectories.

## Source tree

Tree used for the compile, clippy and test runs (`source_tree/`): the patches applied to upstream `mainnet-v1.86.1`, 13 files modified and 8 added.

| Check | Result |
|---|---|
| `cargo check -p sui-core` | exit 0 |
| `cargo clippy -p sui-core -p consensus-core --all-targets --all-features` with the repository flags | exit 0, one warning (unused test helper `set_snapper_object_stance_votes` in the ported `block.rs`) |
| consensus-core library tests | 405 passed, 0 failed, 6 ignored (5 in the Snapper branch's `evaluation.rs`, 1 in upstream `dag_state.rs`) |
| Snapper tests of consensus-core, three runs | 31 passed, 4 ignored, each run |
| `sui-core` observation tests, three runs | 4 passed each run |
| `sui-core` consensus manager tests, two runs | 3 passed each run |
| all 1,044 `sui-core` library tests, each in its own process | 1,044 exit status 0 |
| rustfmt hunk counts per changed file | equal to the same file in the Snapper branch (`fmt_hunks.txt`), except one hunk in `snapper_observation.rs`, fixed afterwards |

Order of events: these checks ran on the tree before two comment edits (in `commit.rs` and `snapper.rs`, which referred to removed components) and one rustfmt fix in `snapper_observation.rs`. The edits changed no code. The clippy run and the all-tests run were not repeated after them. After the edits, rustfmt hunk counts for the changed files were checked again and match the Snapper branch. The clean-checkout run below used the final tree.

## Clean checkout

A fresh clone of upstream at `a303423c935923b65499483aaf0a6c53b376cf37`, with the two patches applied by `git apply` (patch hashes in `clean_checkout/checkout.txt`). The Rust and `Cargo.toml` content of this clone has the same tree hash as the working tree the patches were cut from.

| Check | Result |
|---|---|
| consensus-core library tests | 405 passed, 0 failed, 6 ignored |
| `sui-core` observation tests | 4 passed |
| `harness/build.sh` (release `sui`, `sui-node`, mixed `lifecycle` client) | exit 0, hashes in `clean_checkout/SHA256SUMS` |

## Observer run with binaries from the clean checkout

`observer_rerun/` holds one run of the figure 3 workload (574 transactions, 20 tx/s, schedule hash `8ddfaadb3d...`, byte-identical to the original) with `SNAPPER_OBSERVE=1` and `SNAPPER_OBSERVE_SHARED=1`, started by `harness/run_observer.sh` using only files of this package.

- All four validators exited 0, no panic line, client exit status 0.
- Per-class transaction counts equal those of figure 3: 147 mixed, 291 owned, 136 shared. No transaction was unregistered. The report lists no problems.
- Median of ordering minus certificate, per class, in this run and in figure 3:

| Class | This run (ms) | Figure 3 (ms) |
|---|---|---|
| mixed | 54.99 | 54.17 |
| owned | 55.19 | 54.07 |
| shared | 55.17 | 54.60 |

These are two different runs on one host, and the numbers agree within about 1.1 ms. The percentile conventions of `endpoints_report.py` (this run) and `verify.py` (figure 3) differ, so the differences should not be read as a measured effect. The rerun shows that the reduced tree produces the log lines figure 3 is computed from, for the same classes and counts. It does not show the two builds are equivalent in any other way, and it is one run.

## Figures

Checked on a clean copy of this package with the evidence archive extracted from `snapper-evaluation-evidence-v1.tar.gz`.

| Check | Result |
|---|---|
| `verify.py` | exit 0; recomputed `attempts.csv`, `events.csv`, `summary.csv` are byte-identical to the shipped files |
| `render.py` | runs; the regenerated three-page PDF has identical extracted text and pixel-identical pages (150 dpi) compared with the shipped PDF |
| published PDFs against the reference PDFs from which they were taken | byte-identical (`Sui-preliminary-figures.pdf` SHA-256 `43a789570a68e24051e501955eecf0ecab0ee4ffc83f9bd59e6eda806f99b774`) |
| regenerated against shipped PDF, bytes | differ in the creation time and in two embedded font subsets (the regenerated file is 4 KB larger) |
| numbers printed in the PDF against the CSVs | equal (bar labels 10.08, 19.77, 50.16, 100.23, 199.93, 399.95; mean p50 range 183.8 to 190.7 ms; gaps 54.1, 54.6, 54.2 ms) |
| schedules | all 30 baseline schedules and the observer schedule regenerate with the recorded SHA-256 |
| `analysis/c1_report_tests.py test_config.json out.json` | checks 15/15, negative controls 26/26, aggregate 7/7 |
| `analysis/c2_check_tests.py` | 6 cases, 0 failed |

`verify.py` in this package differs from the script that produced the published figures in the paths it reads and in how it checks the run configuration (`figures/verify.py.diff` is the complete difference). It checks the checksums listed in `data/figure-inputs/SHA256SUMS`, which names the three input CSVs with their original hashes. The configuration check reads the original and public hashes from `evidence/SANITISATION.json`, because the public configuration is a reduced copy. `render.py` is byte-identical to the script that produced them.

## Publication tree

The tree was copied to an empty directory and the evidence archive was extracted from the tarball. The figure checks above ran in that copy. In addition:

| Check | Result |
|---|---|
| SHA-256 of all 365 files of the archive against `evidence-manifest/FILES.sha256` | all match |
| `verify.py` with one field of `evidence/config.baseline.json` altered | fails an assertion |
| both patches applied to a fresh clone of upstream `a303423c...` | apply cleanly; the 21 changed files and the tree hash equal those of the tree that was built, tested and rerun |
| scan of the tree and of the archive (including compressed records) for key material, access tokens, host paths, e-mail addresses, personal names, non-loopback addresses | no findings |

## Not verified

- That the larger working tree behind figure 3 and the reduced tree are equivalent beyond the single rerun above.
- Repeatability of figures 1 and 2 on another host. The series was not rerun.
- A full run of `run_series.sh` (30 runs).
