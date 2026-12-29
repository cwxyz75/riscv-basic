# Draft for the owner's approval: TCP replies owed to a connection are limited per connection (T412)

Not approved. No spec file is edited until the owner approves this text; then it is appended to `docs/specs/S9-SPEC.md` word for
word in T412's PR, and the decision is recorded in `docs/records/decisions.md`.

## Amendment 2026-12-29: the challenge-ACK limit is per connection

1. In section 4 (segment processing), "Challenge ACKs are limited to 100 a second in all." reads: "A connection sends at most
   **10 limited replies a second**: challenge ACKs, ACKs to unacceptable segments carrying no data or FIN, repeated SYN-ACKs, and
   resets answering a bad ACK in SYN-SENT or SYN-RECEIVED. There is no limit shared between connections for these, so no peer's
   traffic uses up another connection's replies; the total is bounded by the number of connections. An unacceptable segment
   carrying data or a FIN is acknowledged without a limit."
2. In the limits table, the row "RSTs sent; challenge ACKs sent | 100 per second each, in all" reads two rows: "RSTs to no
   connection | 100 per second in all" and "limited replies of one connection | 10 per second".

**Approved by the owner, 2026-12-29** (OD475). The line above saying it is not approved is superseded.
