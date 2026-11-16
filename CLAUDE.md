Read `AGENTS.md`: it is the entry point for agents in this repo.

## Build and test (this fork)
- Dev build, ~3 s incremental: `SOUNDCRAFT_FEATURES=asio CARGO_TARGET_DIR=D:/ai/Projects/Soundcraft/build/bt-c15-fast cargo build --profile fast -p soundcraft --features asio` (`[profile.fast]` = release without LTO). Close the running app first: the exe stays locked.
- Tests: `CARGO_TARGET_DIR=D:/ai/Projects/Soundcraft/build/bt-c15-fast cargo test --profile fast -p soundcraft-engine -p soundcraft-ui-egui`. Engine code uses `crate::io` helpers, never `std::fs` (enforced by `file_access` test and a `.claude` hook).
- Release (MSI + portable zip to the GitHub fork): the `release` skill in `.claude/skills/`; user-invoked only.
- Work on copies of sessions, never originals. Capture the real app with the `ptx-capture` skill.
