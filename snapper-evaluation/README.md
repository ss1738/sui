# Snapper evaluation on Sui v1.86.1

[View the preliminary figures](figures/Sui-preliminary-figures.pdf) · [Reproduce the results](REPRODUCING.md)

Figures 1 and 2 measure latency and throughput on unmodified Sui. Figure 3 uses a separate build with the Snapper observer to measure how long before ordering it sees a certificate.

| Figure | Shows | Data |
|---|---|---|
| 1 | client latency (p50, p95, p99) against target load, unmodified upstream Sui v1.86.1 | 30 valid runs: 6 rates, 5 seeds |
| 2 | successful transfers per second against target load, same runs | same runs |
| 3 | log time of the observer's certificate and of the ordering commit, per transaction class | one run of 574 transactions |

All runs used four validators on one machine over loopback and open-loop Poisson load: owned-object transfers for figures 1 and 2, a mix of owned, shared and mixed transactions for figure 3. They do not measure capacity, wide-area behaviour, or a difference between Snapper and upstream.

## Figure 3

For each transaction, we took the third-earliest of the four validators' timestamps for each event and subtracted the certificate time from the ordering time. The median gap was about 54 ms in each class. For shared and mixed transactions, the observer tracked only the owned inputs.

No transaction executed early. The gap measures when the observer logged each event. It does not establish a speedup over Sui or sequential certification.

| | Source | Role |
|---|---|---|
| Original build | a larger working tree whose additional research code was present and disabled (binary hashes in `PROVENANCE.md`) | produced the data drawn in figure 3 |
| Reduced public implementation | the patches in this directory | the source published here |
| Clean-checkout rerun | binaries built from the reduced implementation | repeated the workload once (see `verification/`) |

The rerun matched the original counts for owned (291), shared (136) and mixed (147) transactions. The median gaps were within 1.12 ms of the originals at the reported precision. This check covers the events used in Figure 3. It does not establish that the builds behave identically.

## Contents

| Path | What it is |
|---|---|
| `patches/` | the source change against upstream `mainnet-v1.86.1` (`a303423c935923b65499483aaf0a6c53b376cf37`): two patches, applied in order |
| `client/` | load clients: `lifecycle.baseline.rs` (figures 1 and 2) and `lifecycle.mixed.rs` (figure 3) |
| `harness/` | run scripts, build script, config tool |
| `analysis/` | schedule generators and checks, run reports, the endpoint report for figure 3, and tests |
| `workloads/` | the 30 runs and the SHA-256 of every schedule |
| `figures/` | plotting and verification scripts, plotting CSVs in `internal/`, and PDFs |
| `data/figure-inputs/` | the reference CSVs `verify.py` compares against, with checksums |
| `evidence-manifest/` | name, size and SHA-256 of the evidence archive and of every file in it |
| `verification/` | recorded checks |
| `REPRODUCING.md` | what each kind of reproduction shows, and how to run it |
| `PROVENANCE.md`, `LICENSING.md`, `LICENSE` | origin of each file, authorship, licence |

The evidence archive `snapper-evaluation-evidence-v1.tar.gz` (148 MB) is a release asset of <https://github.com/ss1738/sui/releases/tag/snapper-evaluation-v1.0>, not part of the branch.

## The source change

This branch already includes the port. To apply the same changes to a separate clean checkout of `mainnet-v1.86.1`, run these commands from that checkout’s root. Set `EVAL` to the absolute path of this directory first.

```sh
git apply "$EVAL/patches/0001-consensus-core-snapper-protocol-state.patch"
git apply "$EVAL/patches/0002-snapper-observation-records.patch"
```

The port changes consensus code. Blocks carry a field for object stance votes, the proposer queries the tracker when building a block, and `Core` shares the vote tracker. The Figure 3 run did not measure whether proposed blocks contained stance votes.

Set `SNAPPER_OBSERVE=1` to log events under `snapper_observation`. Add `SNAPPER_OBSERVE_SHARED=1` to include transactions with shared inputs. The observer tracks received and committed blocks separately. Its decisions do not schedule execution or feed back into voting, proposal construction or finalization. This was checked by reading the patches and by the recorded runs, not by a dedicated test.

## Limits

- The binaries of figures 1 and 2 are identified only by their SHA-256 in the run metadata. How they were built is not independently established, and repeatability on another host was not measured.
- Seed 103 at 10 tx/s was repeated after two validators exited with status 134 at shutdown. Both attempts are kept. The figures use the repeat. `REPRODUCING.md` gives the effect on the mean p99.
- The evidence archive holds the records needed to recompute the published numbers. It omits resource samples, checkpoint dumps, run setup records and the full validator logs of the baseline series. Absolute paths of the original machine are replaced by `<run-dir>`; `SANITISATION.json` in the archive lists every changed file with its hash before and after.
- Building with the patches gives one warning: the unused test helper `set_snapper_object_stance_votes` in the ported `block.rs`.
- The consensus-core test suite has 6 ignored tests: 5 evaluation experiments that the Snapper branch marks `#[ignore]` (four start live validator networks, one is a controlled split experiment) and 1 in upstream's `dag_state.rs`. No `#[ignore]` was added.
- `snapper_observation.rs` has four tests, which cover registration only.

## Authorship and licence

Satyawan Singh, with the assistance of Claude (Anthropic), ported [the Snapper implementation](https://github.com/LefKok/snapper-sui/commit/524d80b0da79a45345e20b2df524861125004295) to Sui and prepared the evaluation. See [provenance](PROVENANCE.md) for contributions and [licensing](LICENSING.md) for Apache-2.0 notices.
