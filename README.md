# ag

A Rust CLI to index, search, read, and continue local Claude Code, Codex, and Devin CLI sessions. SQLite FTS5 provides word search; Rust regex provides pattern search. No server, account, API key, or model calls are needed to index and read conversations.

## Start here

```sh
./install.sh
ag index
ag search 'wayland|clipboard' --regex
ag read codex:SESSION_ID --page 1
ag resume
ag resume codex:SESSION_ID
ag resume codex:SESSION_ID --agent claude
```

`./install.sh` builds the release binary and links `~/.local/bin/ag` to it. Ensure `~/.local/bin` is on your PATH to call `ag` from any directory. If the checkout already has an index, the installed link keeps using it. Keep the checkout in place and rerun the installer after source updates. Use `--bin-dir PATH` to choose another destination, or `--binary PATH` to install an existing build.

The executable `./ag` remains available as a checkout-local launcher. It uses this checkout's `.local/index.sqlite` by default, regardless of your current directory. Run `ag index` to discover and index your local conversations.

Running `target/release/ag` or `target/debug/ag` directly also selects this checkout's existing `.local/index.sqlite`, independently of the current directory. The launcher and checkout binary therefore search the same data.

As an alternative, `cargo install --path . --locked` copies a standalone binary, whose default index is `$XDG_DATA_HOME/agent-sessions/index.sqlite` or `~/.local/share/agent-sessions/index.sqlite`. `AG_DB` or `--db PATH` overrides either default. The checkout launcher honors both overrides too. Missing or empty indexes produce an actionable error when searching, rather than a misleading zero-result response. `ag stats` displays the selected database path. Indexes and handoffs are local private data; they are excluded by `.gitignore`.

The installer also appends these two lines to global agent instructions, without duplicating them on repeat runs:

```text
The `ag` CLI indexes and searches local Claude, Codex, and Devin conversations, with paginated transcript reading.
Run `ag --help` (and `ag <command> --help`) to learn how to search, read, refresh the index, or resume sessions.
```

It updates or creates Codex's [`~/.codex/AGENTS.md`](https://learn.chatgpt.com/docs/agent-configuration/agents-md) (or its existing global override), Claude's [`~/.claude/CLAUDE.md`](https://code.claude.com/docs/en/memory), and Devin's [`~/.config/devin/AGENTS.md`](https://docs.devin.ai/cli/extensibility/rules). Existing [Pi](https://raw.githubusercontent.com/earendil-works/pi/main/packages/coding-agent/docs/configuration.md) and [Copilot](https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-custom-instructions) profiles get notes in their user instruction files too. An existing [OpenCode global AGENTS.md](https://opencode.ai/docs/rules/) is updated; otherwise OpenCode continues inheriting Claude's global instructions rather than having that fallback masked. Standard profile-directory environment overrides are honored. `--no-instructions` installs only the executable; `--instructions-home PATH` targets a separate profile home for portable setups and testing.

## Search sessions

```sh
ag search 'wayland|clipboard' --regex --page 1 --page-size 10
ag search '(?i)failed.*build' --regex --agent codex
ag search 'clipboard synchronization'                 # all words, case insensitive
ag search 'clipboard AND (wayland OR x11)' --fts        # explicit FTS5 syntax
ag search 'anchor' --local
ag search 'anchor' --cwd /home/me/Projects/anchor
ag search 'transport' --include-subagents --all-branches
ag search 'clipboard' --json
```

`--local` restricts results to sessions whose recorded working directory exactly matches your current directory. Use `--cwd PATH` to include that directory and its descendants.

Each result is a **session**, with its key, title, matching-entry count, excerpt, source locator, and a ready-to-run `read` command for the matching entry's page. Copies of the same session are not returned separately. Regex searches scan indexed text; word search uses the FTS index. Regex flags such as `(?i)` and `(?s)` are supported; backreferences and look-around are not. A regex matches within one original entry, including across its read-page chunks, rather than across separate messages.

Search uses user, assistant, tool-call, and tool-result text on the selected branch. `--include-internal` adds system/developer messages, reasoning, and context records. `--include-subagents` includes separate Claude and Codex child/guardian sessions. `--all-branches` includes inactive branches retained from the source.

Pages are 1-based; `--page-size` defaults to 20 and accepts 1–500. Search JSON has `total_sessions`, `has_more`, `next_command`, and `sessions`. Each result includes `read_command`. Errors exit nonzero. With `--json`, runtime errors are JSON on stderr.

## Read transcripts

```sh
ag read codex:SESSION_ID
ag read codex:SESSION_ID --page 2 --page-size 20
ag read claude:SESSION_ID --json
ag read devin:SESSION_SLUG --all-branches
ag read claude:SESSION_ID --include-internal
```

Keys are `claude:<native-id>`, `codex:<native-id>`, and `devin:<native-id>`. Claude subagents append `:agent-<id>`. A unique full native ID or unique agent-prefixed key prefix also works. Ambiguous IDs fail with an explanation.

`read` prints numbered entries and an exact next-page command, or “End of transcript.” An entry contains at most **2,000 Unicode characters**. Longer source messages continue as subsequent entries, with character offsets identifying their position. No text is silently dropped between pages. At the default page size, transcript content is bounded to 40,000 characters plus metadata. Changing `--page-size` changes page boundaries. Reindexing a changing conversation may also change boundaries; finish a paginated read against one index snapshot when exact traversal matters.

JSON includes `transcript.session`, `transcript.messages`, `total_messages` (source messages after visibility filtering), `total_entries` (including split chunks), `has_more`, and `next_command`. Each entry has a source ordinal, role, kind, timestamp when available, source locator, active-branch status, text, `text_offset`, and `total_text_chars`.

`read --json` also lists source variants. `--variant NUMBER` reads a particular copy, such as an ATIF export or prompt-history variant. Variant IDs belong to the current index and can change on reindex. Prompt-history-only sessions are labeled explicitly: those records contain prompts, not recovered assistant answers.

```sh
ag list --page 1
ag export codex:SESSION_ID --format markdown --output transcript.md
ag export codex:SESSION_ID --format json --output transcript.json
```

Exports contain the full indexed transcript with the chosen visibility settings. Export files are created with private permissions and existing files are not overwritten. Original non-text attachments, encrypted reasoning, and unsupported record types are not reconstructed; source files remain untouched.

## Resume or switch agents

```sh
ag resume                                            # browse recent sessions, then choose an agent
ag resume --dry-run                                  # browse and inspect the launch without starting it
ag resume codex:SESSION_ID                            # choose an agent for this session in a terminal
ag resume claude:SESSION_ID --prompt 'Continue fixing the tests'
ag resume codex:SESSION_ID --agent devin               # new session with prior context
ag resume --local                                   # browse sessions from the current directory
ag resume devin:SESSION_SLUG --agent claude --cwd /my/project
ag resume codex:SESSION_ID --handoff                   # force a new session
ag resume codex:SESSION_ID --dry-run --json            # inspect executable, argv, env, cwd
```

With no session ID, `resume` opens a browser of recent indexed sessions, newest first, showing the title, original agent, timestamp, working directory, and session key. In a real terminal this is a full keyboard UI: just type to fuzzy-filter live, fzf-style, by title, key, agent, and directory (characters don't need to be contiguous, and matches at a word/path boundary or in a run rank higher). Typing also searches transcript **content**: a session whose body literally contains what you typed is folded into the list even with no title match, marked with a `*` next to its agent tag, and a status line shows the matching snippet for whichever session is highlighted — so you don't have to open every candidate to see why it matched. Opening a preview (`Tab`, `Left`, or `Right`) on a content match jumps straight to the transcript page containing it instead of starting from page one. `Up`/`Down` or `Ctrl-P`/`Ctrl-N` move the selection without touching the filter text; `PageUp`/`PageDown`/`Home`/`End` jump further; `Enter` selects the highlighted session; within the preview, `Up`/`Down` page further, `Enter` resumes straight from there, `Esc` goes back; `Ctrl-U` clears the filter; and `Esc`/`Ctrl-C` quits. When stdin or stdout isn't a terminal — pipes, scripts, tests — `resume` falls back to a numbered, line-based browser instead: `n` / `p` to change pages, `/REGEX` to filter, `/` to clear a filter, a displayed number (or `v NUMBER`) to preview/select, and `q` to cancel.

After selection, choose **Claude, Codex, or Devin**. In a terminal, `Up`/`Down` move and `Enter` confirms (digits `1`-`3` also jump straight to an agent); `Esc` cancels. In the non-terminal fallback, choose by number or name; Enter accepts the original agent, `q` cancels. An explicit session ID also opens the agent menu when stdin is a terminal. `--agent NAME` skips that menu. Scripts with an explicit ID and no `--agent` keep the original agent; JSON mode requires an explicit ID and `--dry-run`. In a terminal, an unresolved session argument opens the browser using that argument as a search filter.

The browser uses the cached index, like search. Run `ag index` to refresh it. Separate subagent sessions are omitted from the recent-session browser, and prompt-history-only entries are labeled. You can still resume an explicitly supplied subagent key using its indexed context.

Native resume uses `codex resume`, `claude --resume`, or `devin --resume` and selects the original supported profile using environment variables. It requires an available original store. Choosing a different agent, using an archive/import/history-only session, or encountering an unsupported profile layout creates a **new session with a context handoff**. In particular, the isolated `devin-share` database found on this machine uses a handoff because its profile path does not match the supported `XDG_DATA_HOME/devin/cli` layout.

Handoffs are private Markdown files beside the index. They contain historical transcript context and retrieval commands. Large handoffs preserve the opening user entry and recent tail, with explicit omission markers; `--max-bytes` changes the default 65,536-byte budget. The complete indexed transcript remains available through `read`. A handoff does not transplant tool state, original attachments, permissions, or filesystem changes. If the original directory is unavailable, pass `--cwd`. Each new handoff automatically sweeps any handoff file older than 7 days, so `.local/handoffs` stays bounded without a separate cleanup step.

`resume` launches the chosen agent and can make that agent's normal model requests. `--dry-run` does not launch it; handoff dry runs still create the reviewable context file. The launcher passes an argument vector directly, without a shell or permission-bypass flags. Live model sessions were not launched during verification; command execution was checked with a stub process.

## Indexing and sources

```sh
ag discover --root "$HOME" --json
ag index --root "$HOME" --root /mnt/backup
ag index --source claude=/some/profile/projects
ag index --source codex=/some/profile/sessions
ag index --source devin-db=/some/profile/cli/sessions.db
ag index --source archive=/some/home-backup.tar.zst
ag index --verify                                    # rehash unchanged sources
ag index --force                                     # reparse everything found
ag sources --json
ag stats
ag check
```

Default discovery walks only the agent stores under HOME (`~/.claude`, `~/.codex`, `~/.config/devin`, and `~/.local/share/{claude,devin,tcode}`), with standard environment overrides for custom Claude, Codex, and Devin data directories. Stores elsewhere, such as project-local Devin homes or backup archives, need `--root`, `--source`, or a `--config` file; already-indexed sources stay searchable either way. Walks skip dependency/build/browser/cache directories and do not follow directory symlinks. Provide explicit source directories to override the usual storage layout. Mounted drives require `--root`; they are not searched automatically. Archive discovery recognizes backup-named tar/tar.gz/tar.zst files. GNU tar and the relevant compression helper are required for archives. Members stream through stdout and are never extracted onto disk.

Supported inputs:

| Input | Behavior |
| --- | --- |
| Claude Code JSONL | Text/content blocks, tools, parent chains, subagent identities, title metadata |
| Codex rollout JSONL | Protocol messages/tools, display-only fallback, repeated-item updates, subagent metadata |
| Devin SQLite | Read-only transaction including committed WAL data; selected main chain plus retained inactive nodes |
| ATIF v1.x JSON | System/user/agent steps, tool calls, results, reasoning, and model metadata |
| tcode imports | Canonical native IDs, readable text/tools, additional transcript-file change detection |
| Claude/Codex prompt history | Searchable historical session evidence, labeled as incomplete history |
| Tar archives | Claude/Codex JSONL members, original member names retained as provenance |

Sources sharing a session key retain separate variants. Canonical preference is native transcript/database, ATIF, tcode import, archive, then prompt history; ties prefer the copy with more entries. This avoids duplicate search results while preserving access to alternate copies. Missing source files are not automatically purged: the last successful index snapshot remains searchable. Resume checks source availability again.

Each changed source is parsed before an atomic transaction replaces its index entries. An invalid complete JSONL record fails that source and keeps its last successful snapshot. An unfinished final line is deferred and retried. Unknown event types are counted rather than interpreted as messages. Size/mtime fingerprints provide fast unchanged-source checks; `--verify` adds SHA-256 checks. Fingerprints cover Devin's WAL and tcode transcript dependencies. Parser-version changes invalidate cached interpretations. New index files and handoff/export files are mode 0600 on Unix; new data directories are mode 0700.

Record-size limit: 256 MiB per JSONL record or standalone JSON document. Archive transcripts stream and may exceed that size in total. Errors and incomplete sources are visible in index output and `sources`; a failed import makes `index` exit nonzero. The index rejects existing unrelated SQLite databases before applying any schema changes.

For repeatable source selection, pass `--config sources.json`; see [sources.example.json](sources.example.json). Paths in config are literal paths; shell variables and `~` are not expanded inside JSON.

## Verification

```sh
cargo test --locked --offline
cargo clippy --all-targets --locked --offline -- -D warnings
cargo fmt --check
ag check
```

Tests cover CLI session pagination, transcript chunk reassembly, Unicode and regex behavior, source deduplication, FTS replacement/rollback, malformed/partial records, selected branches, committed SQLite WAL reads, same-size/mtime edits, imported transcript dependencies, archive reads, profile selection, bounded handoffs, file permissions, and literal process arguments.

Protocol references: [Codex CLI](https://learn.chatgpt.com/docs/developer-commands?surface=cli), [Claude CLI](https://code.claude.com/docs/en/cli-reference), [Devin CLI](https://docs.devin.ai/cli/reference/commands), and [ATIF](https://docs.harborframework.com/agents/atif). Native on-disk formats are implementation details and can change. Embedded ATIF subagent trajectories, cloud API retrieval, encrypted backup repositories, VM disk inspection, and semantic/vector search are outside this version.
