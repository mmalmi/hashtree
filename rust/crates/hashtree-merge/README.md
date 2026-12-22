# hashtree-merge

Deterministic path-based and causal multi-writer merge primitives for hashtree.

- **Path overlays (`merge_path_sources`)**: normalized paths, explicit tombstones, deterministic source precedence, and hidden-entry provenance.
- **Causal multi-writer merge (`merge_causal_snapshots`)**: authorized writer allowlists, per-writer causal ancestry (`seq`, `parents`, `observed`), encrypted/hash-only CID identity matching, maximal-frontier order-independent resolution, content-hash convergence, explicit tombstones, `local_only` fallback roots, and `WriteWrite`/`WriteDelete` conflict provenance.

It does not attempt to provide CRDT rename or move semantics.
