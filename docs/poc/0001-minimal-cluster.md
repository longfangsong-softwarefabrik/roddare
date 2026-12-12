# PoC 0001: a minimal runnable cluster

Status: Implemented 2026-12-12. Unit tests pass; the end-to-end script (`scripts/e2e.sh`) passes against a real Docker daemon.

Derived from `docs/prd/0001-cluster-manager.md`. Terms in **bold** are defined in `CONTEXT.md`. Architectural decisions are recorded in `docs/adr/`.

## Goal

Prove the core loop that sets roddare apart from Docker Compose: an operator declares **Container Services**, the cluster places each one on a **Machine** of its choosing, and an **Instance** that exits comes back by itself.

## Scope

### Included user stories (PRD 0001)

| Story | What the PoC delivers |
|---|---|
| 1 | `roddare init` creates the cluster on the first **Machine** |
| 2 | `roddare join <addr> --name <machine>` adds a **Machine** (no proof of authorization, see 87) |
| 6 | OS and CPU architecture **Labels** detected automatically |
| 7 | Custom **Labels** given when joining, and added or removed later from the command line |
| 8 | List **Machines** with status, **Labels** and **Services** (no **Drain**) |
| 13 | Declare a **Container Service** by image and configuration |
| 17, 18 | Start a **Service** with one command; it is an ordinary persistent **Service** |
| 19 | Duplicate **Service** names are rejected on submission |
| 20 | Changing a **Service** replaces its **Instance**, with a brief interruption |
| 21 | Remove a **Service** |
| 31 | The cluster keeps correcting reality towards the **Desired state** |
| 32, 33 | The cluster picks the **Machine**; **Placement constraints** by **Machine** name or **Label** |
| 36, 37 | An unplaceable **Service** waits with a reason and starts once a suitable **Machine** appears |
| 45 | An **Instance** whose process exits is restarted |
| 52 (partly) | Running **Instances** are untouched while the **Coordinator** is down |

### Excluded

Everything else in PRD 0001, in particular:

- **Machine** loss, failover, leftover clean-up and **Drain** (stories 9–12, 47–51)
- **Native Services** (14–16), although the design keeps room for them
- **Stacks**, preview and export (23–30)
- Resource declarations and limits (34, 35)
- **Volumes** and **Pinned Services** (38–44)
- Health checks (46)
- Name-based reachability and published ports (54–58)
- **Secrets** (59–63) and private registries (22)
- **Tasks** and **Runs** (64–73)
- Logs, exec, **Events** and upgrade (75–81)
- Web interface (83), **Access keys**, encryption and join authorization (86–90)

## Architecture

One Rust binary, `roddare`, built on tokio, axum, reqwest, clap and bollard. Two roles run inside it:

- the **Coordinator**, which runs once per cluster;
- the **Keeper**, which runs once per **Machine**.

`roddare init` starts the **Coordinator** together with a **Keeper** for the first **Machine**, so the first **Machine** runs **Instances** like any other. `roddare join` starts only a **Keeper**.

```
            CLI (roddare service/machine ...)
                       │ HTTP/JSON
                       ▼
              ┌──────────────────┐
              │   Coordinator    │── desired-state.json
              └──────────────────┘
                 ▲      ▲      ▲   heartbeat: report Instances,
                 │      │      │   receive assigned Services
         ┌───────┴┐ ┌───┴────┐ ┌┴───────┐
         │ Keeper │ │ Keeper │ │ Keeper │
         └───┬────┘ └───┬────┘ └───┬────┘
             ▼          ▼          ▼
          Docker Engine API (bollard)
```

### Coordinator

- Serves the HTTP/JSON API. The command line is only a client of it, so everything the command line does is available programmatically from day one.
- Holds the **Desired state** (**Services** and **Machine** **Labels**) in a single JSON file, written atomically (write to a temporary file, then rename). The state survives a **Coordinator** restart. The JSON file is a PoC choice, expected to be revisited.
- Keeps the observed state, the **Instance** status reported by **Keepers**, in memory only (ADR 0003).
- Runs placement and tells each **Keeper** which **Services** are assigned to it.
- Never connects to a **Keeper**. **Keepers** always initiate (ADR 0001).

### Keeper

- On start, joins the **Coordinator** under a **Machine** name. Rejoining under an existing name counts as the same **Machine** reconnecting, and its **Labels** and address are updated. The PoC does not detect two **Keepers** using the same name.
- Detects `os` and `arch` **Labels** from the Docker daemon it drives, and accepts custom ones via `--label key=value`.
- Every few seconds sends a heartbeat that reports its **Instances** and receives the **Services** assigned to it.
- Runs a reconciliation loop that compares the assigned **Services** with the containers that are actually running, and closes the gap (ADR 0002):
  - creates a missing **Instance**, pulling the image if it is not present;
  - replaces an **Instance** whose **Service** changed;
  - removes an **Instance** whose **Service** is no longer assigned;
  - restarts an exited **Instance** with exponential back-off (1 s, doubling, capped at 30 s), reset after 60 s of stable running, with no retry limit.
- Manages only containers labelled `roddare.machine=<machine name>`, named `roddare-<service name>`, on the default bridge network.
- When the **Coordinator** is unreachable, changes nothing: running **Instances** keep running (ADR 0003).
- When the **Keeper** itself restarts, adopts its existing containers by label instead of recreating them (ADR 0003).

### Service declaration

| Field | Meaning |
|---|---|
| `name` | Unique across the cluster; a duplicate is rejected on submission |
| `image` | Image from a public registry |
| `command` | Optional; overrides the image's command |
| `env` | Environment variables |
| `constraints` | Optional **Placement constraints**: a **Machine** name, or **Label** equality |

Changing any field replaces the **Instance**.

### Placement

1. Keep the **Machines** that satisfy every constraint.
2. Among them, choose the one with the fewest **Instances**.
3. If none qualifies, the **Service** waits with a reason, such as "no Machine with label gpu=true", and is placed as soon as one qualifies.

Once placed, a **Service** stays on its **Machine**. The one exception: if an update changes its constraints so that the current **Machine** no longer satisfies them, it is placed again.

### Machine status

A **Machine** whose heartbeat is overdue is shown as `stale`. Nothing else happens, because failure handling is out of scope. **Machines** cannot be removed.

## Command line

```
roddare init --name <machine> [--listen <addr>] [--state <file>] [--label k=v]...
roddare join <coordinator addr> --name <machine> [--label k=v]...

roddare service run <name> --image <image> [--env K=V]... [--on <machine>] [--constraint k=v]... [-- <command>...]
roddare service ls
roddare service rm <name>

roddare machine ls
roddare machine label <machine> <k=v | k->...
```

`service run` on an existing name updates that **Service**. The client finds the **Coordinator** through `--coordinator` or `RODDARE_COORDINATOR`, and defaults to the local one.

- `service ls` shows the name, image, **Machine**, state and restart count. The state is one of:
  - `waiting: <reason>`
  - `pulling`
  - `running`
  - `restarting (last exit <code>)`
- `machine ls` shows the name, **Labels**, last heartbeat (or `stale`) and **Services**.

## Demonstration environment

A single Mac runs `roddare init --name m1` and two or three `roddare join` processes (`m2`, `m3`). All of them share the OrbStack Docker daemon. Each **Keeper** touches only containers that carry its own **Machine** label. Its detected **Labels** come from the Docker daemon (`os=linux`, `arch=aarch64`), so the rule that **Container Services** never run on macOS **Machines** still holds. The same binary is meant to run unchanged on separate Linux hosts later.

## Testing

- **Unit tests**, with no Docker: placement (constraints, least-loaded choice, waiting reasons) and the **Desired state** (validation, duplicate names, persistence round trip).
- **End-to-end script**, run by hand against a real Docker and kept out of CI. It covers:
  1. `init` `m1` and `join` `m2`.
  2. Run two **Services** and check that they land on different **Machines**.
  3. Kill a container and check that it is restarted and its restart count rises.
  4. Update a **Service**'s image and check that the **Instance** is replaced.
  5. Run a **Service** constrained to `gpu=true` and check that it waits with a reason. Join `m3 --label gpu=true` and check that the **Service** starts there.
  6. Stop the `init` process and check that every container keeps running. Start it again and check that the containers are adopted, not recreated, and the **Services** are still listed.
  7. Remove a **Service** and check that its container is gone.
