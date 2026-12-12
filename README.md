# roddare

A cluster manager for a handful of machines on one network, operated by a single trusted person or group. It sits between Docker Compose and Kubernetes: declarative and multi-machine, with as few concepts as possible.

See `CONTEXT.md` for the domain language and `docs/` for the PRD, ADRs and PoC scopes.

## Building

```sh
cargo build --release
```

The result is a single binary, `target/release/roddare`. It runs on Linux and macOS and needs access to a Docker daemon (for Container Services). If the socket is not at the default path, set `DOCKER_HOST` as the Docker CLI does.

## Trying it out

On the first Machine:

```sh
roddare init --name m1
```

On each additional Machine:

```sh
roddare join <coordinator addr> --name m2
```

Then declare Services from anywhere that can reach the Coordinator:

```sh
roddare service run web --image nginx:alpine
roddare service ls
roddare machine ls
roddare service rm web
```

The command line is only a client of the Coordinator's HTTP/JSON API, so everything it does is available programmatically from day one. Point clients at a remote cluster with `--coordinator <addr>` or `RODDARE_COORDINATOR`.

## Testing

- Unit tests (no Docker): `cargo test`
- End-to-end script against a real Docker daemon: `scripts/e2e.sh` (run by hand, kept out of CI)