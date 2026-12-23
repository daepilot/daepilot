# Hosting a relay

`daepilot-relay` is a small server that joins a computer and the user's phone when neither can call the other. Both call the relay, and it passes messages between them. A user turns it on in an app that offers it; without a relay, daepilot works in the same network or over Tailscale.

It isn't published yet: there is no download and no image, you build it from this repository.

## What you can and can't see

The messages are sealed between phone and computer. As the owner of the relay you can't read them, change them or pretend to be the computer.

You can see, or find out:

- the addresses of both sides, and the computer's public key
- which computer is connected and which address connects to it, when, how long and how much is sent
- the sizes and times of messages, which say something about what is being done

You can also slow connections down or cut them. The relay writes none of this down: its log has counts only. A proxy in front may keep a log of its own.

## What others can do

- Whoever knows a computer's id can see whether that computer is connected to your relay. Every paired device knows it; it is part of the address it uses.
- The limits per address can be got around by somebody with many addresses. An IPv6 /56 counts as one address. Against a flood from many places you need something in front of the relay.

## Build and run

You need a server the internet can reach, a name for it such as `relay.example.com`, and Rust.

```sh
cargo build --release -p daepilot-relay
export DAEPILOT_RELAY_TOKEN="$(openssl rand -base64 32)"
./target/release/daepilot-relay --proxy
```

It listens on `127.0.0.1:8787` and speaks plain HTTP there, for a proxy on the same server. Whether it runs:

```sh
curl http://127.0.0.1:8787/healthz
```

says `ok`.

### Docker

From the root of this repository:

```sh
docker build -f relay/Dockerfile -t daepilot-relay .
docker run -d --name daepilot-relay --restart unless-stopped \
  -p 127.0.0.1:8787:8787 --ulimit nofile=65536:65536 \
  -e DAEPILOT_RELAY_TOKEN -e DAEPILOT_RELAY_PROXY=true daepilot-relay
```

## Encryption (TLS)

Devices and computers only connect with `wss://`, so the relay needs a certificate: a proxy's or its own.

### Behind Caddy

Caddy gets the certificate by itself. The whole Caddyfile:

```
relay.example.com {
	reverse_proxy 127.0.0.1:8787
}
```

### Behind nginx

```nginx
server {
    listen 443 ssl;
    server_name relay.example.com;
    ssl_certificate     /etc/letsencrypt/live/relay.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/relay.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8787;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_read_timeout 120s;
        proxy_send_timeout 120s;
    }
}
```

nginx needs two connections for each one it passes on: raise `worker_connections` if you expect many.

Behind any proxy, start the relay with `--proxy`. It then takes the caller's address from the last entry of `X-Forwarded-For`, which the proxy must add. Without a proxy leave it out, or callers could claim any address. With two proxies in a row, the last entry is the first proxy: that one then counts as the caller.

### With its own certificate

```sh
./target/release/daepilot-relay --listen 0.0.0.0:443 --cert fullchain.pem --key privkey.pem
```

It reads the files once, so restart it when the certificate is renewed. On Linux a program needs a permission for port 443: `setcap cap_net_bind_service=+ep daepilot-relay`.

## Options

On the command line, or in the environment: `--hosts` is `DAEPILOT_RELAY_HOSTS`, and so on. The command line wins.

| Option | Default | |
|---|---|---|
| `--listen` | `127.0.0.1:8787` | address and port. In the Docker image `0.0.0.0:8787` |
| `--cert`, `--key` | none | certificate and private key, PEM files |
| `--proxy` | off | callers' addresses are in `X-Forwarded-For` (`true` or `false` in the environment) |
| `--token` | none | only computers that know it may use the relay |
| `--hosts` | 5000 | computers at a time |
| `--devices` | 64 | devices at a time for one computer |
| `--share` | 16 | of those, from one address |
| `--address` | 256 | connections at a time from one address. A computer has one, and one more for each device connected to it |
| `--waiting` | 1000 | connections that are still being made |
| `--rate` | 4194304 | bytes per second for one device, both ways together |
| `--idle` | 120 | seconds until a silent device is let go. Both sides say something every 30 seconds, so keep it above that |

A message is at most 65535 bytes; larger ones come in parts.

## Token

Without a token anybody's daepilot may use your relay. With one, a computer needs it once, when an app turns the relay on:

```
remote.enable {"relay": "wss://relay.example.com", "relayToken": "…"}
```

Devices don't need it. Put it in the environment, not on the command line, where other users of the server can see it. To change it, restart the relay with the new one; every computer then has to be given it.

## How large a server

Measured once, on a desktop computer with Windows, without TLS of its own:

- 10100 quiet connections (5000 devices and their computers): about 40 MB of memory, 4 KB each. The system needs some more for each, and a certificate of its own does too; that wasn't measured.
- 60 KB sent through each of the 5000, one after the other: about 2 seconds, and no more memory afterwards.

So the smallest server is enough for a team, and the network is used up before the memory. Every connection is an open file: the relay takes as many as the system lets it have (`ulimit -Hn`, `LimitNOFILE` in systemd, `--ulimit nofile` in Docker). Make that more than the connections you expect.

One relay is one process. Two behind one name don't know of each other's computers.

## Stopping and updating

`Ctrl+C` or `SIGTERM` closes all connections and ends it within 5 seconds. It keeps nothing on disk, so an update is: get the new source, build, start again. Computers and phones connect again by themselves, a computer within a minute.
