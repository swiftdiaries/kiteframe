# Domain documentation

Kiteframe is a single-context repository.

Before exploring or implementing a ticket, read the root `CONTEXT.md` when it
exists and the relevant decisions under `docs/adr/`. Proceed silently when a
referenced domain document has not been created yet; domain-modeling workflows
create them lazily as terminology and decisions become stable.

Use glossary terms in ticket titles, tests, implementation plans, and review
findings. Respect explicit `_Avoid_` guidance. If proposed work contradicts an
ADR, surface the conflict instead of silently overriding the decision.

The expected layout is:

```text
/
├── CONTEXT.md
├── docs/adr/
└── src/
```
