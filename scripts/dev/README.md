# Development scripts

Tools for working on the workspace on a Linux build host; none of them is part of a
release. They find the workspace from where they are (`common.sh`) and keep everything
they make — logs, states, results, profiles — in the build kit beside the repository
(`../build-kit`, or `IDN_BUILD_KIT`), with the SDKs and test media that are never in the
repository either. The release programs are `target/release` (or `IDN_BIN`).

| Script | What it does |
|---|---|
| `capped.sh NAME MAXMEM JOBS cargo-args…` | cargo in a memory-capped user scope without swap, logging memory and CPU temperature each second to `build-kit/logs/NAME.mem` (an overrun kills the build, not the machine) |
| `test-all.sh [seq\|par]` | the full test run, debug and release: builds both, then cargo-nextest (each test a process of its own, the programs side by side; `.config/nextest.toml`: no retries, GPU and real-time groups one at a time) and the doc tests, and the browser Voice library's tests with Node.js; `par` runs the two profiles at once. Summary in `build-kit/test-all/summary.txt`, with the tests that skipped themselves counted by need (a database, a GPU, …); `IDN_TEST_REQUIRE=postgres,s3` (or `all`) makes a skip for want of one of these a failure, per-test times in `target/nextest/default/junit.xml`. Needs cargo-nextest (the prebuilt one, `build-kit/nextest`) |
| `prune-target.sh [--delete]` | removes the build folder's leftovers: crates' copies from earlier builds that no current build uses (cargo lists each build's units; the builds are package.sh's for Windows, `scripts/programs.sh`; the test builds; the clippy checks, Linux and Windows); nothing those builds use is removed; what only a `cargo build` by hand made goes, and is built again when next asked for. Takes the heavy-build lock (`scripts/lock.sh`) and runs its builds through `capped.sh`. Without `--delete`: what it would remove |
| `profile/` | for measuring the programs: `lib.sh`, the GPU samplers (`gpu-sample.sh`, `gpu-procs.sh`) and the Python tools: `startup.py` (what starting costs: ready time, CPU, memory, GPU held), `soak.py` (a process sampled over time), `switcher_state.py` (the switcher's frame timing), `link_load.py` (messages on the Site Manager's link from fake machines), `lossy.py` (a network path with loss) |
| `profile/lib.sh` | `measure LABEL PID [WARM] [WINDOW]`: CPU, page faults, memory (RSS and the process's own), perf profiles; sourced by a script of measurements |
