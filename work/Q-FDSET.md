---
id: Q-FDSET
kind: decision
title: "S9-SPEC says 256 descriptors: amend it, and should FD_SETSIZE rise to 1024?"
area: libc
horizon: long
refs: [OD373, OD374, docs/specs/S9-SPEC.md]
---
S9-SPEC 9.1 and the limits table of its section 12 say the C library has 256 descriptors. Since OD373 (libc-scale) the soft limit starts at
1024 and the hard limit is 65,536, so the spec is out of date. `FD_SETSIZE` is still 256, as the spec says, and `select` refuses an `nfds` past
it with `EINVAL`, so it cannot watch a descriptor of 256 or more (`poll` can). Linux and the BSDs use 1024.

1. Amend the spec's descriptor count to what was built?
2. Raise `FD_SETSIZE` to 1024 (needs the same amendment)?
