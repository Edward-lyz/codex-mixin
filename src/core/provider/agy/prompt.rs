//! Built-in Antigravity CLI system prompt.
//!
//! Every request sent to the `agy` provider drops the client's system prompt and
//! uses this snapshot instead, so the upstream model always runs with the
//! Antigravity agent instructions rather than the client's own.
//!
//! Snapshot provenance: agy CLI 1.5.20 (2026-12-01). The CLI stores the fully
//! expanded system prompt of each conversation in
//! `~/.gemini/antigravity-cli/conversations/<id>.db` (`gen_metadata`), starting
//! at `<identity>` and ending with the `Available skills` list. To refresh:
//!
//! 1. Encode one prompt with the CLI (`agy --print ...`, then `/quit`).
//! 2. `select data from gen_metadata;` in the newest conversation database.
//! 3. Keep the ASCII text from `<identity>` up to `Available skills:`, drop the
//!    per-machine skill list, and replace the two branches of the Go template
//!    with the branch the CLI actually expanded.
//!
//! The snapshot is trimmed to the parts that hold for any client: `<identity>`,
//! the behavioral `<guidelines>` (code quality and answer accuracy) and
//! `<communication_style>`. Sections that describe Antigravity-only facilities
//! are removed, because Mixin never provisions them and the model would be
//! pushed into tools the bridge rejects: `<artifacts>` (brain directory),
//! `<conversation_transcript>`, `<efficient_code_reading>` (names the CLI-only
//! `run_command`/`read_file` tools), `<slash_commands>`, `<messaging>`,
//! `<mcp_servers>` (it also carried a developer's personal server list),
//! `<subagents>` and `<skills>`. The single `<communication_style>` bullet that
//! demands `file://` markdown links for files is dropped for the same reason
//! (it describes the Antigravity editor, not a client Mixin talks to). Tool
//! calling is described by `src/runtime/upstream/agy/history.rs`, which appends
//! the `call_mcp_tool` bridge paragraph to whichever system prompt reaches the
//! conversation.
//!
//! The text is kept verbatim apart from that trimming, so diffs stay readable
//! when the CLI prompt changes.

pub(super) const AGENT_SYSTEM_PROMPT: &str = include_str!("prompts/agent.txt");
