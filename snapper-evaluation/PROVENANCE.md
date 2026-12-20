# Provenance and attribution

## Lineage

The patches target [Sui mainnet-v1.86.1](https://github.com/MystenLabs/sui/commit/a303423c935923b65499483aaf0a6c53b376cf37). The Snapper implementation comes from [Lefteris Kokoris Kogias’s commit on ccs27-experiments](https://github.com/LefKok/snapper-sui/commit/524d80b0da79a45345e20b2df524861125004295), based on Sui protocol version 127. The source branch has a single commit. Its history does not identify individual contributions beyond the recorded credits: the commit message names Grok Build as a co-author. The port, observer, clients, harness, analysis and figure scripts were written by Satyawan Singh with the assistance of Claude (Anthropic) through Claude Code, under Satyawan Singh's direction.

## What is whose, file by file

"From the Snapper branch" means the file exists in commit `524d80b0`. "Changed lines" is the number of differing lines (both sides) between that file and the file here. It includes the effect of the different base release and of the port, and cannot separate the port from the observation hooks. "Added / removed" is against upstream v1.86.1.

| File | Origin | Added / removed vs upstream | Changed lines vs branch file |
|---|---|---|---|
| `consensus/core/src/snapper.rs` | from the Snapper branch | +800 / -0 | 44 |
| `consensus/core/src/snapper_tracker.rs` | from the Snapper branch | +1566 / -0 | 132 |
| `consensus/core/src/evaluation.rs` | from the Snapper branch (test module) | +1163 / -0 | 17 |
| `consensus/core/src/block.rs` | from the Snapper branch, ported | +114 / -0 | 136 |
| `consensus/core/src/core.rs` | from the Snapper branch, ported | +2 / -10 | 1477 |
| `consensus/core/src/proposer.rs` | from the Snapper branch, ported | +15 / -3 | 236 |
| `consensus/core/src/commit.rs` | from the Snapper branch, ported; two decision fields added for observation | +8 / -0 | 34 |
| `consensus/core/src/commit_finalizer.rs` | from the Snapper branch, ported | +5 / -0 | 249 |
| `consensus/core/src/authority_node.rs` | from the Snapper branch, ported | +99 / -0 | 180 |
| `consensus/core/src/transaction_vote_tracker.rs` | from the Snapper branch, plus observer hooks | +123 / -2 | 30 |
| `consensus/core/src/commit_observer.rs` | from the Snapper branch, plus observer and decision delivery | +158 / -6 | 555 |
| `consensus/core/src/lib.rs` | from the Snapper branch, module list | +12 / -0 | 15 |
| `consensus/core/Cargo.toml`, `Cargo.lock` | one dependency added (`serde_json`) for the observer | +1 / -0 each | not compared |
| `consensus/core/src/snapper_observer.rs` | new, this study | +1658 / -0 | none in the branch |
| `consensus/core/src/snapper_record.rs` | new, this study | +138 / -0 | none |
| `consensus/core/src/snapper_evidence.rs` | new, this study | +246 / -0 | none |
| `consensus/core/src/snapper_delivery.rs` | new, this study | +76 / -0 | none |
| `crates/sui-core/src/snapper_observation.rs` | new, this study | +259 / -0 | none |
| `crates/sui-core/src/consensus_manager/mod.rs` | two lines: enable observation from the environment | +2 / -0 | |
| `crates/sui-core/src/lib.rs` | one line: module declaration | +1 / -0 | |

Outside the patches, `client/lifecycle.baseline.rs` and `client/lifecycle.mixed.rs` are new in this study. Upstream v1.86.1 has no `lifecycle` binary. Only import lines of the clients also occur in upstream's `sui-benchmark` crate (about 8 percent of substantial lines, all `use` statements). The analysis, harness and figure scripts are new in this study.

The source change is two patches, split by the origin of the file. `0001` holds the files that come from the Snapper branch and are ported (`snapper.rs`, `snapper_tracker.rs`, `evaluation.rs`, `block.rs`, `core.rs`, `proposer.rs`, `commit.rs`, `commit_finalizer.rs`, `authority_node.rs`). `0002` holds the rest. Three files in `0002` (`commit_observer.rs`, `transaction_vote_tracker.rs`, `lib.rs`) also contain code from the Snapper branch: those lines are the ones not added for observation. The patches are tested only as a pair, applied in order.

## What was left out of the working tree

The working tree that produced figure 3 contained further research code that none of the three figures uses. That code and its call sites are not in this package, and nothing here depends on it. The reduced tree was checked by building, clippy, the test suites and the runs recorded in `verification/`.

## Which binaries produced which figure

- Figures 1 and 2: unmodified upstream v1.86.1 binaries (`sui` SHA-256 `5669b3abb50e6f667fb06e5e447035126a77e1f10f73329b6d1e835dab82182c`, `sui-node` `743bfe2844adfbc1cea60e4f50c2ad0668a8bba80ac939308f463bd244c90eb2`), no Snapper code. Client: `client/lifecycle.baseline.rs`.
- Figure 3, the original build: binaries built from a larger working tree than this package (`sui` `f036a09d775c220cc99f13e0f42146a4ed99e8790320c9c3cf10042ebe34fa0a`, `sui-node` `238b132a5900594d536ee59c1365f30ff7d5d3b4f87986d2fe0a2eb161e257a2`), run with `SNAPPER_OBSERVE=1` and `SNAPPER_OBSERVE_SHARED=1`. The additional code was present and disabled. Client: `client/lifecycle.mixed.rs`. The data of figure 3 come from this run only.
- The reduced implementation: the source of this package. Its independent rerun of the same workload is recorded in `verification/` and is a separate measurement. It is not the data of figure 3.

## Licence

See `LICENSING.md`.
