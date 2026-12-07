# Access

`decide` is the one place a lever has meaning. A gate maps what it sees to an
`Operation` and asks `decide`; never add a lever check inside a gate.

- Add a new kind of attempt as an `Operation` variant with a row in
  `decide`'s table tests, and say in the PR which routes the S3 route table
  maps to it.
- Keep `TaskAccess`'s fields private, and build a `Permit` only in `decide`.
- Add no dependency: `access-purity` closes the list, so `decide` stays free of
  a database, the network and async.
- Log nothing here. A gate writes its decision-log line through
  `moatless_core::decision_log::Decision`.
