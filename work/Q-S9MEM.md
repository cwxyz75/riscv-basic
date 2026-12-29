---
id: Q-S9MEM
kind: decision
title: "S9-SPEC memory table: the row naming challenge-ACK limiters as a fixed table is stale since OD475"
area: net
horizon: long
---

S9-SPEC's memory table row "TIME-WAIT records, the loopback queue, challenge-ACK and RST limiters" is stale since OD475
(each connection owns its reply limiter; there is no shared challenge-ACK table).

Proposed appended text: "In the memory table, that row reads 'TIME-WAIT records, the loopback queue and the RST limiter';
a connection's own reply limiter is part of its record."

The coordinating session passed on the owner's approval (2026-12-29), but the harness's permission check refused the
spec append by the subagent, so `docs/specs/S9-SPEC.md` is unchanged. To do: the owner approves the edit where it can be
made, it is appended as a user-approved amendment and recorded in `docs/records/decisions.md`, and this item is closed.

Source: T412 (#1596).
