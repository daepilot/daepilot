# daepilot-relay

A small server that lets your phone reach daepilot on your computer when the two can't call each other. Both call the relay, and it passes messages between them. The messages are sealed between phone and computer: the relay can't read or change them. It does see the addresses, who is connected to whom, when, and how much is sent. It writes none of that down.

You need a computer the internet can reach and a name for it, such as `relay.example.com`.

## Run it

Behind a web server that already has a certificate (Caddy, nginx, Cloudflare Tunnel, …):

```sh
cargo build --release -p daepilot-relay
DAEPILOT_RELAY_TOKEN=<long random text> ./target/release/daepilot-relay --proxy
```

It listens on `127.0.0.1:8787`. With Caddy this is all there is to configure:

```
relay.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

With another one, make sure it passes WebSockets on, leaves quiet connections open for more than 30 seconds, and adds the caller's address to `X-Forwarded-For`. Use `--proxy` only behind a proxy: without one, callers could claim any address.

With its own certificate, and no web server:

```sh
daepilot-relay --listen 0.0.0.0:443 --cert fullchain.pem --key privkey.pem
```

Restart it when the certificate is renewed.

In Docker, from the root of this repository:

```sh
docker build -f relay/Dockerfile -t daepilot-relay .
docker run -d --restart unless-stopped -p 127.0.0.1:8787:8787 \
  -e DAEPILOT_RELAY_TOKEN -e DAEPILOT_RELAY_PROXY=true daepilot-relay
```

Then an app turns it on with `remote.enable {"relay": "wss://relay.example.com", "relayToken": "…"}`.

## Options

`daepilot-relay --help` lists them all. Each can also be given in the environment: `--hosts` is `DAEPILOT_RELAY_HOSTS`.

- `--token`: without one, anybody's daepilot may use your relay. Better in the environment than on the command line, where other users of the server can see it. Devices don't need it.
- `--hosts`, `--devices`, `--address`, `--waiting`, `--rate`, `--idle`: how much of the server it may use. A household or a small team needs no changes.

## Good to know

- `GET /healthz` answers `ok`.
- Once a minute it prints how many daemons and devices are connected, if that changed.
- On Ctrl+C or `SIGTERM` it closes all connections and ends within 5 seconds. Computers and phones connect again by themselves.
- Ten thousand quiet connections took about 40 MB of memory in a test (without a certificate of its own, and without what the system itself needs for each). Each connection is an open file. It takes as many as the system lets it have (`ulimit -Hn`, `LimitNOFILE` in systemd, `--ulimit nofile` in Docker): make that more than the connections you expect.
- One relay is one process. Two of them behind one name don't know of each other's daemons.
