# Reproducing the three figures

Run the commands below from `snapper-evaluation/` unless a step specifies another directory.

| Level | Input | Output | What it shows | Time |
|---|---|---|---|---|
| A | the three CSVs in `figures/internal/` | the three PDF pages | that the drawing code turns the tabulated numbers into the published figures | seconds |
| B | the raw per-transaction records of the original runs (evidence archive) | the same three CSVs | that the tabulated numbers follow from the recorded measurements | seconds |
| C | nothing recorded; you build and run the experiments | new measurements | that the experiment can be repeated on another host | hours |

Level A redraws the figures. Level B checks their inputs against the recorded runs. Level C reuses the schedules, but timings will vary across runs and hosts.

## Level A: figures from the supplied CSVs

Requirements: Python 3.13 and Matplotlib 3.10.8. Nothing else.

```
cd figures
python3 render.py
```

`render.py` reads `internal/summary.csv`, `internal/attempts.csv` and `internal/events.csv` and writes `share/01-client-latency.pdf`, `share/02-successful-transfers.pdf`, `share/03-observer-timing.pdf`, the three-page `Sui-preliminary-figures.pdf`, and SVG and PNG copies in `internal/`.

Two PDFs made by this script from the same CSVs are not byte-identical, because the PDF embeds its creation time and the font subsets can differ with the Matplotlib and fontTools versions. Compare them by content. In the check recorded in `verification/`, the regenerated PDF and the published PDF had identical extracted text, identical glyph positions, the same embedded font names and pixel-identical pages at 150 dpi. They differ in creation time and in the size of two embedded font subsets (the regenerated file is 4 KB larger).

## Level B: CSVs from the raw records

Requirements: Python 3.13 (standard library only for this step) and the evidence archive `snapper-evaluation-evidence-v1.tar.gz`, extracted so that `evidence/` sits next to `figures/`. The archive is 148 MB and is a release asset at <https://github.com/ss1738/sui/releases/tag/snapper-evaluation-v1.0>, not part of the branch. Check its SHA-256 against `evidence-manifest/ARCHIVE.tsv` after downloading. The SHA-256 of every file in it is listed in `evidence-manifest/FILES.sha256`.

The archive is a reduced copy of the original run records, prepared for publication. It keeps what is needed to recompute the published numbers: per-transaction client records, schedules, run metadata, shutdown status, reports, and the validator logs of the two observer runs. The absolute path of the original machine was replaced by `<run-dir>` in 41 text files. The run configuration was reduced to its upstream arm. The run metadata records the hash of the original configuration, so `evidence/SANITISATION.json` states the hash of the original file and of the public copy, and lists every edited file with its hash before and after. `verify.py` checks the metadata against the original hash and the public copy against the public hash.

```
cd figures
python3 verify.py
```

`verify.py` recomputes everything from the recorded runs and stops with an assertion if anything disagrees. It checks for each of the 31 attempts: the arm, rate, seed, binary hashes and configuration hash in the run metadata; the schedule hash, the schedule indices and offsets; one record per scheduled transaction with a unique digest; disjoint coin and gas objects; the driver path and a successful status with an effects digest; the shutdown status; the saved validity flag; and the reported percentiles. It then recomputes the per-rate means and Student t intervals, compares them with `data/figure-inputs/per_rate.csv`, and rewrites `internal/attempts.csv`, `internal/summary.csv` and `internal/events.csv`. It recomputes the observer timings for page 3 from the validator logs of the observer run.

This does not independently verify signatures, replay the network, or establish that the recorded binaries were built from the stated source. It also reads the data the experiment wrote and so cannot detect a fault in the experiment that the data do not show.

Methodology of the figures:

- Percentiles use linear interpolation at (n minus 1) times the quantile. Each point is the equally weighted mean of five run-level statistics, not a percentile of pooled transactions.
- Intervals are pointwise two-sided Student t intervals with four degrees of freedom, computed from the unrounded seed estimates. They assume independent runs and describe seed-to-seed variation only. They do not include host or topology variation. No formal comparison between rates was performed.
- Seed 103 at 10 tx/s was repeated because two validators exited with status 134 at shutdown in the first attempt. Both attempts are kept in the archive and in `data/figure-inputs/per_run.csv`. The repeat used the same arm, binaries, client, configuration and schedule (checked by `verify.py`). The figure uses the repeat. The mean p99 at 10 tx/s is 225.475 ms with the repeat, 235.491 ms with the original instead, and 227.889 ms with both omitted.
- The analysis covers 468,074 successful transfers scheduled in the measurement phase of the 30 valid runs. Of these, 701 had a completion time at or after the scheduled end of the window. The goodput numerator counts successful scheduled transfers even when the completion fell in the drain period. Figure 2 therefore shows how the Poisson schedule varied around its target and cannot estimate a maximum sustainable throughput.
- Page 3 uses only the observer run with the shared and mixed workload (574 transactions, including a 5 second warm-up). For each transaction, the first received-view certificate log line and the first committed-view ordering log line of each validator are collected separately, and the third timestamp of each event is used. The difference is computed per transaction before taking the median. The log times reflect observation and scheduling on one host. The observer derives certificates from blocks and does not read explicit Snapper votes. Shared-input transactions were registered by their owned inputs only and excluded from fast decisions.

Three limits of page 3 to keep in mind. It shows no execution gain, no protocol safety result and no advantage over sequential certification. No early execution was enabled. The run used one seed.

## Level C: regenerating the measurements

This repeats the experiments on your own host. Expect different numbers.

The original runs used one Linux machine with 32 vCPUs (Intel Xeon Platinum 8488C). This was read from the machine after the runs and is not in the run metadata. Requirements: bash 4 or later, `/proc`, `sha256sum`, enough open files (`ulimit -n 65536`), Python 3 for the analysis, the Rust toolchain of the Sui checkout, and no other load: the run scripts refuse to start while `sui-node`, `cargo` or `rustc` is running. The run scripts start `sui-node` with a dead HTTP proxy so that the node's usage statistics are not sent anywhere.

1. Check out upstream Sui at tag `mainnet-v1.86.1` (commit `a303423c935923b65499483aaf0a6c53b376cf37`) twice: one tree stays unmodified for the upstream arm, one gets the patches in `patches/` for the observer arm (see `README.md`).
2. Build each tree and a client: `harness/build.sh <tree> <client source> <output dir>`. Use `client/lifecycle.baseline.rs` for figures 1 and 2 and `client/lifecycle.mixed.rs` for figure 3. The binaries embed the revision string, which `build.sh` fixes to the upstream revision.
3. Write the config with the hashes of your binaries: `harness/make_config.py --arm upstream=<dir> --out config.json`. For the observer run add `--arm observe_shared=<dir> --drain-s 20`.
4. Figures 1 and 2: `C1_CONFIG=config.json C1_BIN_DIR=<upstream binaries> C1_CLIENT=<baseline client> harness/run_series.sh <output dir>`. This runs the 30 runs (6 rates, seeds 101 to 105; 30 s warm-up, 120 s measurement, 60 s drain) one at a time, and stops after two invalid runs in a row. The schedules are regenerated by `analysis/c1_schedule.py` and are byte-identical to the originals for the same seed and rate (`workloads/schedule_hashes.tsv`). Expect several hours.
5. Figure 3: `C1_CONFIG=config.json C1_BIN_DIR=<observer binaries> C1_CLIENT=<mixed client> harness/run_observer.sh <output dir>`.
6. To draw your own figures from new runs, arrange the bundles in the layout `verify.py` reads (see the `evidence/` tree in the archive), and decide separately what to do with an invalid run. The seed 103 repeat of the original series was decided by hand.

What the original runs do not establish: they ran four validators on one host over loopback, so latency here contains no network delay and the committee shares one machine's CPUs. The results say nothing about a geo-distributed deployment, about capacity, or about a Snapper result. Original-run binaries are identified only by the hashes in the run metadata. Figure 3 was measured with binaries built from a larger tree than the one in this package (see `PROVENANCE.md`); `verification/` records a rerun with binaries built from this package.
