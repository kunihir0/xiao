# ADR 0004: Build or borrow

Status: accepted. Amends ADR 0001 (dependency policy).

## Context

ADR 0001 adds a dependency only when a slice uses it. It does not say when
xiao should write the code itself. xiao already owns its Rust+ client and its
FCM/MCS push client, and the maintainer prefers first-party crates wherever
xiao can reasonably build them. Without a written rule, each slice argues the
same question again.

## Decision

Build first party when all of these hold:

- xiao would use a small part of the crate;
- the first-party code stays under about 2,500 lines, tests excluded;
- it needs no `unsafe` (the workspace forbids it);
- it is not one of the borrowed kinds below.

Always borrow, from a maintained crate:

- cryptography, randomness and secret wiping;
- TLS and certificate verification;
- the async runtime;
- the database driver, query builder and migrations (Diesel, per ADR 0001);
- general parsers for untrusted network input: HTTP/1, WebSocket framing,
  protobuf;
- an outside protocol that changes often and has a maintained crate, such as
  the Discord gateway and REST rate limits. Where no crate fits, as with
  Rust+ and FCM/MCS, xiao builds its own client.

Every ADR and spec that adds or keeps a third-party crate names it and says
which rule keeps it. Replacing a crate already in use is its own slice, with
regression tests written before the switch.

## Consequences

- xiao owns more code and its tests, including code on security boundaries
  such as the login service's router.
- The dependency graph and the supply-chain surface shrink: one TLS stack,
  no framework crates for small jobs.
- Reviews check the rule: a new crate without a stated reason is sent back.

## Revisit trigger

- A first-party crate grows past about 2,500 lines or keeps needing fixes
  that a maintained crate already has.
- A security finding in first-party code that a maintained crate would have
  prevented.
