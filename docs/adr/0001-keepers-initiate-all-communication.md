# ADR 0001: Keepers initiate all communication with the Coordinator

Status: Accepted, 2026-12-12

Terms in **bold** are defined in `CONTEXT.md`.

## Context

The **Coordinator** has to tell each **Keeper** which **Services** to run, and has to learn what each **Machine** is actually running. Either side could open the connection:

- **Push**: the **Coordinator** calls each **Keeper**. Every **Keeper** must then listen on a port, be reachable from the **Coordinator**, and authenticate incoming calls.
- **Pull**: each **Keeper** calls the **Coordinator**. Only the **Coordinator** listens.

The cluster is small (2–10 **Machines**, PRD 0001), on one network, and has no promised recovery time. Losing contact with a **Machine** has to be detected eventually (stories 47–51), and joining has to prove authorization (story 87).

## Decision

**Keepers** open every connection. The **Coordinator** never connects to a **Keeper**.

A **Keeper** sends a heartbeat every few seconds. The heartbeat reports the state of the **Keeper**'s **Instances**, and the response carries the full set of **Services** currently assigned to that **Machine**. The **Keeper** reconciles against that set (ADR 0002).

The response carries the whole assignment rather than changes since the last heartbeat. A missed or repeated heartbeat is therefore harmless.

## Consequences

- Only the **Coordinator** exposes a port. A **Keeper** needs no inbound firewall rule and no listening service, which keeps joining a **Machine** to one command (story 2).
- Authorization has one direction to check. The **Coordinator** verifies **Keepers** when they join and on every heartbeat (stories 86, 87).
- The missing heartbeat is the natural signal for detecting a lost **Machine**, so no separate probing is needed.
- Changes reach a **Machine** only at its next heartbeat, a delay of a few seconds. This is acceptable because nothing promises immediate effect.
- Operations that need the **Coordinator** to reach into a **Machine** on demand do not fit this model as it stands. Examples are reading logs (story 75) and running a command inside an **Instance** (story 78). They will need a **Keeper**-initiated long-lived channel or a similar reverse path, decided when they are designed. Opening inbound connections to **Keepers** would reverse this ADR.
- Heartbeat traffic grows linearly with the number of **Machines**. At roughly ten **Machines** this is negligible.
