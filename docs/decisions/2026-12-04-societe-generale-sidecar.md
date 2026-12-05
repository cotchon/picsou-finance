# ADR: Société Générale through a Chromium sidecar

- Date: 2026-12-04
- Status: Proposed

## Context

PSD2 aggregation does not reach SG savings or life insurance. SG has no public retail API; its
login page uses a shuffled keypad and a script-built request.

## Decision

A `sg-auth` sidecar drives the real login page in Chromium and clicks the keypad, then reads the
site's JSON interfaces, and its older pages where no JSON answers. No credential is stored.

## Alternatives

- **Plain HTTP sign-in**, as woob does: needs the keypad obfuscation reimplemented; fragile.
- **Keypad relayed to the member** (as for BNP): keeps the code out of the backend, but adds a
  step and a protocol; the keypad here reads reliably without it.

## Consequences

The code transits the backend and the sidecar in memory. Reconnecting needs the code again once
the bank ends the session, whose lifetime is not yet known.
