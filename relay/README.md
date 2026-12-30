# daepilot-relay

A small server that joins a computer and the user's phone when neither can call the other. What it passes on is sealed: it can't read it.

```sh
cargo build --release -p daepilot-relay
./target/release/daepilot-relay --help
```

How to host one: [docs/relay.md](../docs/relay.md). What it speaks: [docs/protocol.md](../docs/protocol.md), "Relay".
