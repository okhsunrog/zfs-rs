# Fuzz targets

Coverage-guided fuzzing of the on-disk parsers (the untrusted-input
boundary). Run with the pinned nightly:

    cargo +nightly-2026-07-22 fuzz run <target> -- -max_total_time=60

Targets: `nvlist`, `label`, `dnode_ub_bp`, `zap`.

Found and fixed: an out-of-bounds slice in `DnodePhys::parse` when a
corrupted dnode's `extra_slots`/`bonuslen` claimed space past the buffer.
