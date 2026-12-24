# Repository guidance

- Run `scripts/check.sh` before pushing. CI runs the same script.
- Make the smallest change that works. Add a rule, state, retry or lock only for a failure that has
  happened, and name that failure in the test's comment.
- Other programs read the `PUT /api/v1/video/score` body and the `--events-file` ledger, so renaming,
  removing or repurposing a field breaks them.
- Extend an existing test before adding one. Assert payloads, ledger events or HTTP, not tracker
  fields, and cover the hot path and at most one failure per contract.
- Inline single-use bindings. Give a repeated string literal a const.
- Comment only what the code does not show. Write docs in plain sentences that say what the thing does.
- No AI attribution lines in commits or pull request descriptions.
