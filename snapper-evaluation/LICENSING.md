# Licensing

Everything in this directory is offered under the Apache License, Version 2.0 (`LICENSE`, the text distributed with Sui), with the exceptions and notices below.

## Third-party material

- Upstream Sui (MystenLabs/sui, `mainnet-v1.86.1`) is Apache-2.0. Its copyright notices are unchanged. The patches modify files that carry the header `Copyright (c) Mysten Labs, Inc.` and keep it.
- The Snapper protocol code ported by `patches/0001-*` and parts of `patches/0002-*` comes from `https://github.com/LefKok/snapper-sui`, commit `524d80b0da79a45345e20b2df524861125004295`. That repository distributes the Sui `LICENSE` (Apache-2.0). The files carry the Sui header `Copyright (c) Mysten Labs, Inc.` and keep it. This package adds no copyright claim over that code.

## Original contributions

The following were written for this study by Satyawan Singh, who offers them under Apache-2.0 with copyright held by Satyawan Singh (2026):

- `client/`, `harness/`, `analysis/`, `figures/render.py`, `figures/verify.py` (a modified form of an earlier script of the same study), `workloads/`, the documents, and the data files derived from the study's own runs;
- the new source files in `patches/0002-*` (`snapper_observer.rs`, `snapper_record.rs`, `snapper_evidence.rs`, `snapper_delivery.rs`, `snapper_observation.rs`) and the added lines in existing files.

These files have no per-file header, because the scripts that produced the published numbers and figures are kept byte-identical to the versions that were used. The new Rust files in `patches/0002-*` carry the Sui header `Copyright (c) Mysten Labs, Inc.` that the Sui repository requires on new source files. That header does not mean Mysten Labs wrote them.

The two clients carry the same header because they build inside the Sui tree.
