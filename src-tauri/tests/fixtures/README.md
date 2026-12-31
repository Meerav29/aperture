# Transcript fixtures

`claude-windows.jsonl` and `codex-windows.jsonl` are sanitized records from
Windows sessions.

`claude-turn-boundaries.jsonl` holds Claude Code record shapes that were **not**
captured on the owner's hosts. They come from real transcripts published in two
public repositories, looked up on 2026-12-27. All text except the markers under
test was replaced, paths and IDs were replaced, and each record keeps only the
fields the adapter reads. `version` is the Claude Code version that wrote it.

| `sessionId` | Shape | Source |
|---|---|---|
| `interrupted` | Esc during a turn, with a queued prompt behind it (2.1.296, CLI) | [ChesterRa/cccc](https://github.com/ChesterRa/cccc), `transcript_queued_interrupt.jsonl` |
| `interrupted-tool` | A tool call rejected by the user (2.0.55; the same marker appears in 1.0.43 to 2.0.42) | [daaain/claude-code-log](https://github.com/daaain/claude-code-log), `test/test_data/real_projects` (MIT) |
| `local-command` | `/exit` after a finished turn (2.1.114), then a `!` shell command (1.0.56) | Same as above. The two were in different sessions, so the shell command's timestamps are adjusted. |

These show that the shapes exist. They do not show what the versions installed on
any Aperture host write.

Not captured, so the adapter has no rule for them: a `/compact` summary record
and an assistant record that ends a turn with a stop reason other than
`end_turn`.
