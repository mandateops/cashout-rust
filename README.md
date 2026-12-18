# Cashout

> [!WARNING]
> This repository is an example for testing money flows with MandateOps. It contains deliberately injected faults and is not intended for production use. Do not deploy it or use it to move real money.

Cashout is a Rust reference backend for wallet withdrawals and keyed payouts. The source and tests cover durable state transitions, double-entry ledgering, idempotency, reconciliation, webhook verification, and tenant isolation. External integrations are stand-ins.

## Requirements

- Rust 1.97.1 (from `rust-toolchain.toml`).
- Docker with Compose v2 for the development and integration-test stacks.

## Quick start

```sh
cargo build --locked
```

The development stack is defined in `deployments/compose.yaml`; it requires disposable test credentials and binds the API to `127.0.0.1:8080`.

## Tests and CI

```sh
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked
```

The repository CI runs the Compose integration suite with `docker compose -f deployments/compose.test.yaml run --rm test`. `make test` runs the same suite and removes its test volumes afterwards.

The negative-control tests in `tests/defects.rs` enable one seeded fault at a time. They demonstrate the failure that each guard is intended to prevent: retrying an unkeyed withdrawal twice, releasing funds after an unknown outcome, changing the provider key on retry, or skipping the balance check. These tests demonstrate test sensitivity; they do not prove production safety.

### Commit hooks

Install the repository hook path once per clone:

```sh
git config core.hooksPath .githooks
```

The pre-commit hook runs `cargo fmt --check` and the documented Clippy command.

## Limitations

- The integrations are stand-ins and the example has no production deployment or operational runbook.
- The seeded faults are configuration-controlled negative controls. They are refused when live-provider access is enabled, but configuration and credentials remain the operator's responsibility.
- The tests use PostgreSQL and isolated fixtures; they do not cover every database, network, or provider failure mode.

## API

Amounts are integer cents represented as strings. The main routes are documented by the source and include wallet, bank-account, withdrawal, payout, webhook, health, and reconciliation operations.

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
