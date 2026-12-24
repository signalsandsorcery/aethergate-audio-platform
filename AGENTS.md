# Notes for agents and contributors

The audio device layer: one callback trait, with backends for each system and simulated devices for tests.

Read [README.md](README.md) first: it says what exists today and what is planned. Do not use or document a planned API.

## Rules

- **The audio callback never allocates, frees, locks, waits or makes a system call.** Build what it needs beforehand and hand it over.
- **One contract.** Every backend passes the same contract checks. A new backend runs them before anything else.
- **An input asks first.** A stream never opens a microphone that the user has not allowed.
- **Say what ran on a real device.** Tests use simulated devices. Add a row to [docs/real-devices.md](docs/real-devices.md) only for a run you made.
- **A change comes with the test that fails without it.**

## Before you push

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked --no-fail-fast -- --test-threads 2
```

These are the commands of [the CI workflow](.github/workflows/ci.yml). `rust-toolchain.toml` pins the Rust version, and `rustup` installs it on first use.

On Linux, install `libasound2-dev` and `pkg-config` first. The JACK test needs a JACK server and runs with one thread:

```sh
cargo test -p aethergate-cpal --features jack --locked --test linux_jack -- --test-threads 1
```

The browser part has its own test: `node --test crates/aethergate-web/js/render-ring.test.mjs`.
