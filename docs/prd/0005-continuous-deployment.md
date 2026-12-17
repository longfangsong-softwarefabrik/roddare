# PRD 0005: Official continuous deployment

Status: Draft, requirements agreed 2026-12-17

Terms in **bold** are defined in `CONTEXT.md`.

## Problem Statement

An operator keeps **Stack** files in version control. Today, getting a change from the repository into the cluster means going to the cluster by hand: running the submission command or pasting the file into the web interface after every change. That is easy to forget, and the cluster and the repository drift apart.

PRD 0001 says the programmatic interface is there so that CI and **Services** can operate the cluster. An official continuous deployment tool, comparable to what operators build around other orchestrators, should watch the repository and submit **Stacks** on the operator's behalf (issue #26, under issue #24).

## Solution

roddare offers an official continuous deployment **Service**, which the operator installs like any other **Service**. It is not a new cluster concept: it is an ordinary **Service** that uses the cluster API and the SDK (PRD 0003).

A continuous deployment **Service** is pointed at one git repository and polls it. When the repository's **Stack** files change, it submits them to the cluster as the **Desired state**. The repository is the source of truth: each poll applies the files as they are, so changes made elsewhere to the same **Services** are overwritten, and the cluster is pulled back to what the repository says.

It does not build images: it deploys images that are already in a registry. It does not manage its own declaration: the operator installs it once, and it deploys the rest. Each deployment attempt is recorded as an **Event**, with details in the **Service**'s logs; a failed deployment is reported, not rolled back automatically. Polling is the first trigger; webhooks are a future requirement.

## User Stories

### Installing and running

1. As an operator, I want the official continuous deployment tool to be installed like any other **Service**, so that I learn nothing new to use it.
2. As an operator, I want it to be an ordinary **Service** that uses the cluster API, so that it needs no special support in the core.
3. As an operator, I want it not to manage its own declaration, so that installing it is a separate one-time act and it cannot remove itself.
4. As an operator, I want to install several continuous deployment **Services**, one per repository, so that several repositories can be deployed.
5. As an operator, I want it to keep running while the **Coordinator** is down and resume when it returns, so that a management problem does not lose deployments.

### Connecting to a repository

6. As an operator, I want to point a continuous deployment **Service** at one git repository, so that I know which repository it deploys.
7. As an operator, I want to choose the branch and the path to the **Stack** files, so that it deploys the part of the repository I mean.
8. As an operator, I want private repositories supported with credentials kept in a **Secret**, so that my **Stack** files can stay private.
9. As an operator, I want replacing that **Secret** to take effect without reinstalling, so that rotating repository credentials is one step.
10. As an operator, I want an unreachable repository to be reported with a reason, so that I notice a broken credential or address.

### Deploying

11. As an operator, I want the **Stack** files in the repository submitted to the cluster as the **Desired state**, so that committing a change deploys it.
12. As an operator, I want the repository to be the source of truth, so that the cluster is pulled back to what the repository says on every poll.
13. As an operator, I want changes made outside the repository to the same **Services** to be overwritten by the next poll, so that there is one rule for drift.
14. As an operator, I want **Services** outside the deployed **Stacks** to be left untouched, so that one repository cannot damage unrelated **Services**.
15. As an operator, I want a **Stack** file that is invalid or rejected to be reported with a reason and leave the previous state serving, so that a typo does not take **Services** down.
16. As an operator, I want it to deploy images that are already in a registry and not build images, so that there is no build step to maintain.
17. As an operator, I want it to use the cluster API without an **Access key**, so that I do not manage a credential for it.

### Seeing results

18. As an operator, I want each deployment attempt recorded as an **Event**, so that I can see when and what was deployed.
19. As an operator, I want a failed attempt recorded as an **Event** with a reason, so that I notice a repository or declaration problem.
20. As an operator, I want a deployment counted as successful when the file is accepted and its **Services** converge, so that "deployed" means what I expect.
21. As an operator, I want details of each attempt in the **Service**'s logs, so that I can investigate a failure.
22. As an operator, I want a failed deployment not rolled back automatically, so that the cluster never flips between versions without my decision.
23. As an operator, I want results only in **Events** and logs, not pushed to me, so that notifications stay my choice.

### Triggering

24. As an operator, I want the repository polled periodically, so that deployments need no inbound access to the cluster.
25. As an operator, I want to set how often it polls, so that I can trade timeliness against noise.
26. As an operator, I want a webhook trigger in the future, so that a push can deploy without waiting for the next poll.

## Testing Plans

- **Deploy**: committing a new **Stack** file leads to its **Services** running in the cluster.
- **Drift**: a change made through the command line or web interface to a **Stack**'s **Service** is overwritten on the next poll.
- **Isolation**: **Services** outside the deployed **Stacks** are untouched.
- **Bad input**: an invalid **Stack** file is reported as an **Event** with a reason and leaves the previous **Services** running.
- **Private repository**: credentials from a **Secret** work, and replacing the **Secret** takes effect.
- **Unreachable repository**: reported as an **Event** with a reason; polling continues.
- **Result**: a successful deployment is recorded as an **Event** when its **Services** converge; a failure is not rolled back.
- **Instances**: two continuous deployment **Services** deploy two repositories independently.
- **No build**: only images already in a registry are deployed.
- **Self-management**: removing the deployed **Stack** does not remove the continuous deployment **Service**.
- **Parity**: the tool uses only the programmatic interface available to any **Service**.

## Out of Scope

- Building images from source.
- Webhook triggers in this version.
- Automatic rollback or keeping a history of previous **Desired state** versions.
- Managing its own **Service** declaration.
- Notifications beyond **Events** and its own logs.
- Deploying from sources other than a git repository.
- More than one repository per continuous deployment **Service**.

## Further Notes

- The tool is an ordinary **Service**; `CONTEXT.md` gains no new concept for it.
- It depends on PRD 0003 for reaching the cluster API and for the SDK.
- This is issue #26, under issue #24.
- It does not build images because PRD 0001 put building images from source out of scope.
- It does not roll back because PRD 0001 put change history and rollback of the **Desired state** out of scope.
