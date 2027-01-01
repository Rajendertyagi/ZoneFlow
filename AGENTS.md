# ZoneFlow — Coding Agent Rules

## Lean-First Rules (Mandatory Before Coding)
1. **Explain first in plain English (5 lines max):** Before editing code on any new feature or stage, state: (a) how many files and roughly how many lines you will add, (b) what existing helpers you will reuse, and (c) any new state, counters, or background machinery—and why a simpler sequential flow won't work. Wait for approval if adding >300 lines or a new subsystem.
2. **One rule, one place:** Never copy-paste a validation, encoding, or rollback block across functions—extract one shared helper.
3. **No speculative state:** Every new struct field, flag, or counter must have a real production reader in the same commit.
4. **Simplest standard flow first:** Prefer plain sequential steps over custom multi-wave or complex plumbing unless a concrete failure proves it's required.
