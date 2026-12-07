# ADR-026: Per-bead claim eligibility by model, harness and effort

**Status**: Accepted

**Date**: 2026-12-07

**Decision-makers**: operator (semantics, 2026-12-07); details recorded here for
the implementer of `beadrs-a2371462`

**Amends**: plan §3.5 and `research/specs/needle-cli-contract-v1.md`, which say
model and harness are telemetry only and never enter selection.

## Context

A single fleet now runs workers in several configurations. Each configuration
is a model (for example `claude-opus-5-5` or `gpt-6-sol`), a harness
(`claude-print`, `codex`, `claude-code`, and so on) and a reasoning effort
(`medium`, `high`, `xhigh`). Every worker can claim every ready bead today.
That causes two failures:

- Expensive high-effort configurations spend their weekly subscription quota on
  mechanical beads.
- Cheap configurations claim research and design beads, fail them, and burn
  attempts.

The operator's goal is to spend each week's Claude and Codex quota fully, on
the right work. Only the bead author knows what a bead needs, so a worker-side
routing table cannot get this right.

`claim` already accepts `--model`, `--harness` and `--harness-version`. The
contract defines them as telemetry hints that never affect correctness, and
there is no effort input.

The operator's direction (2026-12-07):

- A bead declares which worker configurations may claim it.
- Opting in (allow) and opting out (deny) are both supported.
- A bead can name many combinations, not just one.
- Every dimension supports wildcards, so combinations do not have to be
  listed one by one.

## Decision

1. **Rules.** An issue may carry an *eligibility set* made of two lists:
   `allow` and `deny`. Each rule has three patterns: `model`, `harness` and
   `effort`. A dimension left out of a rule means `*`. An issue with no rules
   is eligible for every claimant, so existing beads behave exactly as
   before.
2. **Decision function.** A claimant `(m, h, e)` is eligible exactly when both
   of these hold:
   - `allow` is empty, or at least one allow rule matches; and
   - no deny rule matches.

   Deny wins over allow.
3. **Pattern grammar.**
   - A pattern is one or more alternatives separated by `|`, for example
     `high|xhigh`.
   - Each alternative is a glob where `*` matches any run of characters and
     `?` matches exactly one.
   - Matching is ASCII case-insensitive against the whole value.
   - No other metacharacters exist. Whitespace inside a pattern is an input
     error.
4. **Missing claimant values fail closed.** A claimant that does not present
   a dimension matches only a rule whose pattern for that dimension is exactly
   `*`.
   - A constrained allow rule therefore never admits a flagless claimant.
   - A constrained deny rule never fires on one.

   The second point is deliberate: a deny rule is a precise exclusion, not a
   default-deny. A bead that must refuse unidentified workers uses an allow
   rule instead.
5. **Values are free strings.** bead-rs validates syntax only.
   - `effort` uses the conventional vocabulary `low|medium|high|xhigh|max`,
     and harness-specific values are allowed.
   - Which concrete strings a worker presents is the consumer's contract
     (NEEDLE `needle-fd7b3dd3`), not bead-rs's.
6. **Selection.** Eligibility is one more ready-frontier filter. It is
   evaluated inside the same `BEGIN IMMEDIATE` transaction as selection and
   assignment.
   - It never reorders. `fifo-v1`, R019 policies and priority ordering are
     unchanged among the beads that remain.
   - `claim` gains `--effort E`.
   - A targeted `claim ID` on an ineligible issue exits 4 with reason code
     `claimant_ineligible` and does not mutate.
   - A frontier claim skips ineligible issues silently.
7. **Read side.**
   - `show` and `list --json` expose `eligibility: {allow: [...], deny: [...]}`.
     The field is omitted when empty.
   - `list --ready` and `why ID` accept `--model/--harness/--effort`. They
     return only the work that claimant could take, and `why` names the rule
     that decided.
   - Consumers (NEEDLE Explore ranking, subgov demand) count eligible backlog
     per configuration through this filter. They never re-implement matching.
8. **Mutation.**
   - `create` accepts repeatable `--allow` and `--deny` rule arguments of the
     form `model=P,harness=P,effort=P`.
   - After create, `eligibility add|remove|clear ID (--allow R | --deny R)
     --reason TEXT` is a revision-guarded mutation. Each change writes one
     `eligibility_changed` event with the old set, new set, actor and reason.
   - Changing a claimed issue requires the claim credential, matching R042's
     audited priority change.
9. **Persistence.**
   - Rules are part of the issue's native record and use their own table,
     ordered by insertion.
   - Checkpoints and interchange round-trip them.
   - Unknown fields survive, as with every other field.
   - Legacy profiles that cannot express rules report them in the profile
     loss report rather than silently dropping them.
10. **Discovery.** The capability document advertises
    `claim_eligibility: {version: 1}`. Consumers pass `--effort`, or rely on
    eligibility, only when they see it.

## Rationale

- **Per-bead and opt-in.** The bead author knows the bead's needs, and a
  default of "anyone" keeps 50,000+ existing beads and every current worker
  unchanged.
- **Both allow and deny.** "Only xhigh reasoning models" (allow) and "anything
  but the flash GLM tier" (deny) are both natural. Expressing either one
  through the other would mean enumerating the complement.
- **Glob with alternation, not regex.** Glob covers model-version families
  (`claude-*`, `gpt-6-*`) and effort sets (`high|xhigh`), stays trivially
  linear-time inside a write transaction, and leaves no regex-dialect question
  for a clean-room implementation.
- **Filter inside the claim transaction.** A client-side filter followed by
  claim reintroduces the list-then-update race that §3.5 exists to prevent.
- **Alternatives rejected:**
  - Worker-side routing tables (NEEDLE `agent.routing`) choose an adapter after
    claim and cannot stop the wrong worker from taking the bead.
  - Label conventions (`effort:xhigh`) carry no allow/deny semantics, cannot
    be enforced atomically, and are the typed-state-in-labels pattern R042 is
    removing.

## Consequences

### Benefits

- Expensive configurations spend quota only on beads that asked for them, and
  cheap ones stop failing research beads.
- Consumers can size worker pools per configuration from a correct eligible
  backlog.

### Drawbacks

- A bead that admits no running configuration is ready but unclaimable. It
  will look healthy to `show` and `doctor`, the assigned-but-open trap in
  another form. Mitigation: `fleet` and `doctor` report ready issues whose
  allow set matches no configuration claimed from in the last N days, using
  `claim_telemetry`.
- One more surface in checkpoint, interchange and conformance.

### Open question (not implementation authority)

Workspace-level default rules are not part of this decision. An example would
be `issue_type=research` defaulting to `allow effort=high|xhigh`. Per-bead
rules ship first; defaults are reconsidered once usage shows whether authors
set rules reliably.
