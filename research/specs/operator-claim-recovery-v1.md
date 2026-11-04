# Operator claim recovery v1

An operator may recover a claimed issue whose current claim credential is
unavailable by explicitly releasing it. `bead release ID --override-claim
REASON --actor WHO` is the recovery command. Both values must be nonempty after
trimming. The reason is auditable free text and must not contain secrets.
Automation must use the current claim credential and must never pass the
override. Omission of both options is a normal claimant request and conflicts
with exit code 4 when the issue is claimed.

The override is validated and executed in the same IMMEDIATE transaction as
release. It appends a distinct `claim_override` event before the `released`
event. The override event names the issue, actor, reason, prior assignee, and
claim epoch being overridden. Both events become visible in the local change
feed and the automatically published checkpoint. If any part of the release
fails, neither event nor the mutation commits. A missing or blank reason or
actor is a usage error and changes nothing.
