# PRD 0003: In-cluster access to the cluster API, and an SDK

Status: Draft, requirements agreed 2026-12-17

Terms in **bold** are defined in `CONTEXT.md`.

## Problem Statement

Software that runs as a **Service** inside the cluster often needs to know or change what the cluster is doing: a gateway needs the current **Services**, a deployment tool needs to submit a **Stack**, a small dashboard needs to read **Events**.

Today the programmatic interface exists, but a **Service** has no convenient way to use it. The **Coordinator**'s address is the address of whichever **Machine** runs it, which the **Service** does not know and which changes if the **Coordinator** moves. There is no cluster-internal name for it, and reaching it from outside requires a **Machine port**. Every **Service** author would have to discover the address, plumb it in, and hand-write the same HTTP calls.

This is the gap that official solutions such as the gateway (PRD 0004) and continuous deployment (PRD 0005) — and any **Service** the operator writes — sit on. It is the first thing to close under issue #24.

## Solution

Every **Container Service** reaches the **Coordinator** by a reserved cluster-internal name, wherever the **Coordinator** runs, with no **Machine port** declared and no **Access key** presented. A **Service** is inside the cluster because the operator declared it, so it is already trusted.

An official SDK, maintained with roddare, lets a **Service** use the whole programmatic interface without hand-writing HTTP: it covers everything the command line can do. The HTTP interface stays documented, so **Services** in other languages can call it directly.

**Native Services** are not promised name-based access in this PRD; they keep the limitation recorded in `CONTEXT.md`.

This PRD also revises PRD 0001: an **Access key** is for operating the cluster from outside, and an **Event** caused by an in-cluster **Service** names that **Service** instead of an **Access key**.

## User Stories

### Reaching the Coordinator

1. As a **Service** author, I want to call the **Coordinator** by a reserved cluster-internal name, so that I do not have to know which **Machine** runs it.
2. As a **Service** author, I want that name to keep working after the **Coordinator** moves to another **Machine**, so that my configuration does not contain machine addresses.
3. As a **Service** author, I want to reach the **Coordinator** without declaring a **Machine port**, so that reaching the API does not expose anything outside the cluster.
4. As an operator, I want a **Service** to reach the **Coordinator** without an **Access key**, so that I do not have to create and inject a credential for every **Service** that talks to the cluster.
5. As a **Service** author, I want the reserved name to work from a **Container Service** on any **Machine**, so that one rule holds across the cluster.
6. As an operator, I want the reserved name to be distinct from **Service** names, so that it never collides with a **Service** I declare.
7. As an operator, I want the **Coordinator** to remain reachable from outside the cluster the way it is today, so that the command line, the web interface and scripts keep working.

### Trust and attribution

8. As an operator, I want a change made by an in-cluster **Service** to leave an **Event** naming that **Service**, so that I can tell who changed something without managing a credential per **Service**.
9. As an operator, I want every entry point from outside the cluster to require an **Access key** and all communication to be encrypted, so that another device on the network cannot take over the cluster.
10. As an operator, I want every **Access key** to still grant the same full power, so that there is still no permission model to maintain.
11. As an operator, I want an **Event** caused by an outside operator action to name the **Access key** used, so that I can tell who or what changed something.
12. As an operator, I want it documented that any **Service** can operate the cluster, so that I understand the trust boundary I have chosen.

### The SDK

13. As a **Service** author, I want an officially maintained SDK, so that I do not hand-write HTTP calls against the cluster API.
14. As a **Service** author, I want the SDK to cover every operation the command line can do, so that a **Service** is never a second-class client of the cluster.
15. As a **Service** author, I want to read the **Desired state** and the **Observed state** through the SDK, so that a **Service** can react to what the cluster is doing.
16. As a **Service** author, I want to submit and change **Services**, **Stacks**, **Volumes** and **Secrets** through the SDK, so that a **Service** can operate the cluster on my behalf.
17. As a **Service** author, I want to read **Events** through the SDK, so that a **Service** can build on the cluster's history.
18. As a **Service** author, I want the SDK to report failures clearly, so that a **Service** can distinguish a rejected declaration from an unreachable **Coordinator**.
19. As a **Service** author, I want the SDK to follow the cluster API's versioning, so that upgrading roddare does not silently break a **Service**.
20. As a **Service** author working in another language, I want the HTTP interface documented, so that I can use it without an official SDK.
21. As an integrator, I want a documented, stable programmatic interface with the same capabilities as the command line, so that scripts, CI and my own **Services** can operate the cluster.

## Testing Plans

- **Reachability**: a **Container Service** on every **Machine** reaches the **Coordinator** by the reserved name, with no **Machine port** and no **Access key**.
- **Moving**: the reserved name keeps working after the **Coordinator** moves to another **Machine**.
- **Collision**: a **Service** cannot be declared with the reserved name.
- **Trust**: in-cluster calls succeed without an **Access key**; outside calls without one are refused; an **Event** from an in-cluster change names the **Service**; an **Event** from an outside action names the **Access key**.
- **SDK parity**: every operation available on the command line is available through the SDK.
- **SDK stability**: a **Service** built against the SDK keeps working across a roddare upgrade within the same API version.
- **Documentation**: the documented HTTP interface is enough to perform the same operations without the SDK.

## Out of Scope

- Name-based access for **Native Services**.
- Credentials, tokens or per-**Service** permissions for in-cluster calls.
- Official SDKs in languages other than the one chosen.
- A general third-party plugin mechanism; this PRD only makes **Services** able to use the cluster API.
- The gateway itself (PRD 0004) and continuous deployment itself (PRD 0005).

## Further Notes

- This is the first thing to build under issue #24 and is a prerequisite for PRD 0004 and PRD 0005.
- Stories 78 (outside **Events** name the **Access key**), 82 (documented, stable programmatic interface) and 84 (outside entry points require an **Access key** and encryption) of PRD 0001 have moved here and were revised so that an in-cluster **Service** needs no **Access key** and is named in **Events** instead. PRD 0001 keeps the numbering gaps with a pointer.
- `CONTEXT.md` records the relationship: a **Service** inside the cluster reaches the **Coordinator** by a reserved cluster-internal name, wherever the **Coordinator** runs, without an **Access key** and without a **Machine port**; an **Access key** is for operating the cluster from outside.
