# Threat model

Status: living document (ADR-3206). Line numbers are as of the commit that last regenerated this file, and they drift; the symbol beside each one is the stable reference. `crates/regia_core/tests/threat_model_doc.rs` checks that every cited file, symbol and test exists and that every row has a test or says why it has none.

This document says what the engine defends against, and against whom, and names the test behind each mitigation. It describes what was tested. It does not say that any part of the engine is free of faults, and it is not a list of every known gap: a finding that is not yet fixed is tracked until it is fixed, not published here.

Each test added by ADR-3206 was proved once by removing its mitigation locally and watching it fail. The older tests were read to confirm they assert the mitigation, and were not re-proved this way.

## Trusted by design

These are inside the boundary. The engine does not defend against them, and a game developer should not expect it to.

- **The person running the engine and processes of the same user.** They can read the agent token and the project.
- **A project's files.** A project is code. It decides the agent's permissions and output roots in `.regia/agent.toml`, and it names programs to run (`generators/*.toml`, `[editor] code_editor`, `[[tool]]`). Open and run only projects you trust, and treat an agent working in a project the way you treat that project.
- **Dynamic extensions and the hot-reload game library.** Same-build trusted code, running in the host process with its rights. Stamps and capabilities catch mistakes, not hostile code.
- **Third-party decoders and the Lua 5.1 implementation.** They are exercised by fuzzing where the engine reaches them, but their internals are not reviewed here.
- **The operating system, the compiler and the crates in `docs/03-workspace-and-dependencies.md`.** Dependency review is in ADR-2052.

## Boundaries

| # | Boundary | Attacker | What they control | What is at stake | Residual risk |
|---|---|---|---|---|---|
| 1 | [Agent WebSocket server and token](#1-agent-websocket-server-and-token) | A local process or user without the token; a web page in the owner's browser. | TCP connections to the port, handshake bytes, and JSON-RPC frames once authenticated. | Control of the running engine, and through it project files and the permissions the profile grants. | Any process of the same user can read the token file, so same-user code is not kept out. Holding every connection slot for a handshake deadline at a time still delays a real client. The client does not authenticate the server: a process that takes the port after a crash can answer an agent with false results. |
| 2 | [MCP over stdio and HTTP](#2-mcp-over-stdio-and-http) | For HTTP: a web page (DNS rebinding), a local process without the token, and under `--allow-remote` a host on the network. For stdio: nobody; the parent process is trusted. | HTTP requests: every header, the body, the number of connections. | A proxy holding the master token: every session has the project's whole profile. | `--allow-remote` speaks plain `http://`: the bearer token crosses the network in clear, so it belongs behind a tunnel or a TLS proxy. An owner's `--token-file` token may be as short as the check allows; there is no throttle on wrong tokens. |
| 3 | [Planted links in `.regia/agent/`](#3-planted-links-in-regiaagent) | A hostile repository or archive (git stores symbolic links), or another local user. | Whatever stands at `token`, `endpoint.json`, `audit.jsonl`, their temp names, and the folders above them, before the app starts. | Overwriting or appending to a file the link names, or sending a secret as a bearer token. | Owner-only modes exist on Unix only: on Windows the files take the folder's ACL, so the project folder has to be private. A link above the state folder is the user's own layout and is not checked. Same-user code is out of scope. |
| 4 | [Project files from a cloned repository](#4-project-files-from-a-cloned-repository) | The author of a repository the owner cloned. | Every file in it, including `.regia/agent.toml`, `generators/*.toml`, `Regia.toml`, and symbolic links. | The maintainers' account, environment and files. | A project is code. `.regia/agent.toml` is project configuration: it decides the agent's permissions and adds output roots, and project files name programs (`generators/*.toml`, `[editor] code_editor`, `[[tool]]`). Only run an agent or a generator on a project you trust. A name Windows aliases in other ways (`PROGRA~1`, case) still resolves under the root; the rule is about staying inside it. |
| 5 | [Mods, Workshop content and the Lua sandbox](#5-mods-workshop-content-and-the-lua-sandbox) | A mod or Workshop author. | Lua source, the mod's file tree, pak bytes, and which files override others. | Host files, process availability and game state. | Workshop content has no signature and no per-item prompt. C work between hook checks is uncharged until the next check. Mods see the entities the host binds to them. The Lua 5.1 implementation is part of the trusted base. |
| 6 | [Dynamic extensions and `[[tool]]` commands](#6-dynamic-extensions-and-tool-commands) | A repository author or an extension publisher. | The manifest, the library, the tool executable, and the `Regia.toml` keys that enable them. | The host process and the maintainers' account. | A tool has no OS isolation: with an empty environment it can still read the user's files. The library stamp catches a stale build, not a hostile one. |
| 7 | [Network packets and transport identity](#7-network-packets-and-transport-identity) | Anyone who can send a datagram to the server, forge a source address, or sit on the path; a hostile client. | Datagrams and source addresses. | Availability, passwords and tokens, and session integrity. | A client with no pin takes the key it is given on first use, which stops a listener and not an attacker on the path at that moment; pin the key where that matters. A plain `Deny` before keys exist can be forged. The volume of traffic is out of scope. |
| 8 | [Content delivery client and server](#8-content-delivery-client-and-server) | A CDN, a network attacker, a LAN client of `regia content serve`, or a local writer. | Response bytes, and the manifest when a host adopts a fetched one. | Mounted content, the disk, and files under the served root. | Manifests are not signed, so integrity rests on TLS and on where the host got its manifest. `regia content serve` is a development tool: no authentication, no rate limit, one thread per connection, and it serves what is in its root; do not expose it. Packaged files are trusted once installed. |
| 9 | [Save files, replays and demos](#9-save-files-replays-and-demos) | A shared or downloaded save, a synced saves folder, a crafted replay or demo, or an agent client choosing a path. | Every byte of the file, including its CRC. | Availability and the integrity of the world it loads into. | Nothing authenticates a save: a forged one loads, and a game must not treat a save as proof of anything. A registered component in a save is inserted like any other, so a game decides what it registers as saveable. |
| 10 | [Paks and cooked assets](#10-paks-and-cooked-assets) | A mod or Workshop author, or anyone who can change the files on disk. | Every byte of the file. | Memory, a process crash, and the integrity of content. | A pak's hash finds damage; it is unkeyed and excludes the table of contents, so it does not prove who made the file. An in-place cut of a mapped file while a view is served can still raise `SIGBUS` on POSIX; reads go through the file handle once the change is seen. Output is bounded per entry, not per pak. |
| 11 | [Importers](#11-importers) | Whoever supplies a shared source asset, or a project a user cooks or opens. | Source files, their side files, and their `.meta`. | Local files read into a build, and the availability of the cook host or the editor. | Importers run on an development machine over files the owner chose, so treat a cook of unknown content as running a tool on it. Third-party decoders are in the trusted base and are mostly exercised by no-panic fuzzing. Coverage of limits differs by format; a row below is what was tested for that format and no more. |
| 12 | [Crash upload and log scrubbing](#12-crash-upload-and-log-scrubbing) | A network observer, a hostile or compromised collector, or a local process planting files. | The network path, the server's replies, and the contents of `crash-*.txt`. | User names, paths, tokens, and the player's consent. | The scrubber is a list of patterns over text, applied where a row below says. It reduces what leaves; it does not prove nothing sensitive does. A game supplies the consent flag and the endpoint, and the engine ships no collector. `allow_cleartext` turns off the cleartext refusal. |
| 13 | [The DCC feed](#13-the-dcc-feed) | A local process, a web page, a LAN peer under `allow_remote`, or a hostile project's `Regia.toml`. | Frames, `hello` fields and texture paths. | The availability of the editor, scene integrity, and reads of project files. | There is no TLS, also under `allow_remote`. Same-user processes are effectively trusted: the Unix socket needs no token. An accepted peer can use a lot of memory within its limits. The feed is a development feature and is off unless the project turns it on. |
| 14 | [The hot-reload dylib](#14-the-hot-reload-dylib) | The author of the game crate, or anything that can write its sources. | Crate code, `build.rs`, `.cargo/config.toml`, and files under `.regia/hot`. | The editor process and the maintainers' account. | None of these checks is a defense against a hostile library: its initializers run when it is opened. `--game` builds and loads at once, and a change to the sources starts a rebuild with no prompt. |
| 15 | [`regia engine verify` and release trees](#15-regia-engine-verify-and-release-trees) | A mirror, a supply chain, or anyone who can write to the release tree. | Every file in the tree, and the manifest beside them. | Code that later runs on a game developer's machine and CI through Cargo builds. | The manifest travels with the tree and is not signed, so a tree and a manifest replaced together pass: this finds damage and partial replacement, and says nothing about who wrote the pair. An unlisted file is a warning. `verify` is a command to run, not a step of `regia new` or `upgrade-project`. There is no archive code: a release is unpacked with standard tools before `verify` sees it, so traversal, link entries and bombs in an archive are that tool's job. |
| 16 | [The device dev listener (iOS)](#16-the-device-dev-listener-ios) | A host on the same Wi-Fi that is not the dev host; anyone who can make a device run a dev launch. | TCP connections to the device's port, handshake bytes. | Control of a dev build running on a test device. | The token crosses the LAN in clear (plain `ws://`), so a host that can sniff the Wi-Fi can replay it while the app runs; a host that spoofs the dev host's address passes the peer check and still needs the token. Dev builds only. |

## 1. Agent WebSocket server and token

| Mitigation | Code | Test |
|---|---|---|
| Listens on loopback only, on a port the OS picks. | `crates/regia_agent/src/server.rs:130` `start` | `crates/regia_agent/src/server.rs::the_server_binds_loopback_on_an_os_picked_port` |
| Every connection presents the bearer token. | `crates/regia_agent/src/server.rs:264` `authorised` | `crates/regia_agent/tests/protocol_transport.rs::a_wrong_or_missing_token_is_refused`<br>`crates/regia_agent/src/server.rs::rejects_bad_token_and_answers_good_one` |
| A handshake with an `Origin` header is refused, token or not: browsers send one, other clients do not. | `crates/regia_agent/src/server.rs:264` `authorised` | `crates/regia_agent/src/server.rs::handshake_with_an_origin_header_is_refused` |
| The token is 256 random bits (two UUIDv4 values, 244 of them random). | `crates/regia_agent/src/endpoint.rs:42` `new_token` | untested: the quality of the operating system's random source is outside what a test here can show. |
| The token compare takes time that depends on length only. | `crates/regia_agent/src/server.rs:276` `constant_time_eq` | untested: a timing property; `token_comparison` checks the answers, which would stay right with a plain `==`. Timing on a loaded gate host would flake. |
| At most 16 connections. | `crates/regia_agent/src/server.rs:94` `ConnectionSlot` | `crates/regia_agent/src/server.rs::connection_slots_are_capped_and_released`<br>`crates/regia_agent/tests/protocol_transport.rs::connections_over_the_cap_are_refused` |
| One deadline covers the whole handshake, however its bytes arrive. | `crates/regia_agent/src/server.rs:343` `DeadlineStream` | `crates/regia_agent/src/server.rs::a_read_past_the_handshake_deadline_fails_even_with_bytes_waiting`<br>`crates/regia_agent/src/server.rs::a_silent_handshake_gives_its_slot_back` |
| Frames over 16 MiB and messages over 32 MiB end the connection, not the server. | `crates/regia_agent/src/server.rs:44` `MAX_FRAME_BYTES` | `crates/regia_agent/src/server.rs::a_frame_over_the_cap_closes_that_connection_only` |
| A request's parse stops at a memory budget (`request_too_large`). | `crates/regia_agent/src/server.rs:52` `MAX_PARSED_REQUEST_BYTES` | `crates/regia_agent/src/server.rs::a_request_over_the_parse_budget_is_refused` |
| A connection queues a bounded number of notifications. | `crates/regia_agent/src/server.rs:35` `MAX_QUEUED_NOTIFICATIONS` | `crates/regia_agent/src/server.rs::a_connection_queues_a_bounded_number_of_notifications` |
| Each method needs its permission; a denied call answers `F0012` and is audited. `read_only` denies every method not marked as a read. | `crates/regia_agent/src/safety.rs:163` `allows` | `crates/regia_agent/src/dispatch.rs::denied_permissions_answer_f0012_and_audit`<br>`crates/regia_agent/src/safety.rs::read_only_denies_everything_mutating` |
| A tool's scoped token never holds `tools`, `build` or `review`. | `crates/regia_agent/src/scope.rs:22` `ToolScope` | `crates/regia_agent/src/scope.rs::a_scope_never_grants_the_tools_permission`<br>`crates/regia_agent/src/scope_tests.rs::a_scope_never_grants_build_or_review`<br>`crates/regia_agent/src/scope_tests.rs::scoped_calls_stay_inside_their_scope` |
| The client sends the token to loopback only. | `crates/regia_agent/src/client.rs:47` `connect` | `crates/regia_agent/src/client.rs::connect_rejects_a_non_loopback_host` |

## 2. MCP over stdio and HTTP

| Mitigation | Code | Test |
|---|---|---|
| Stdio has no authentication layer: whoever starts `regia mcp` already holds the project. | none | untested: nothing to test; the parent process is inside the trust boundary by design. |
| With no address, `--http` listens on `127.0.0.1` on a free port. | `crates/regia_cli/src/commands/mcp.rs:42` `default_missing_value` | `crates/regia_cli/tests/threat_model.rs::the_http_transport_listens_on_loopback_unless_told_otherwise` |
| A non-loopback address needs `--allow-remote`. | `crates/regia_cli/src/commands/mcp_http.rs:61` `allow_remote` | `crates/regia_cli/tests/mcp_http.rs::a_non_loopback_bind_needs_allow_remote` |
| A foreign `Origin` is refused; a loopback one is allowed. | `crates/regia_agent/src/mcp_http.rs:291` `origin_allowed` | `crates/regia_agent/src/mcp_http.rs::foreign_origins_and_hosts_are_refused` |
| On a loopback bind, the `Host` must be a loopback name (DNS rebinding). Only a port may follow a bracketed address. | `crates/regia_agent/src/mcp_http.rs:262` `is_loopback_authority` | `crates/regia_agent/src/mcp_http.rs::loopback_names_are_recognised`<br>`crates/regia_agent/src/mcp_http.rs::foreign_origins_and_hosts_are_refused` |
| The bearer token is required on every request, on every bind. | `crates/regia_agent/src/mcp_http.rs:318` `admit` | `crates/regia_agent/src/mcp_http.rs::the_token_is_required_and_compared_exactly` |
| The token compare takes time that depends on length only. | `crates/regia_agent/src/mcp_http.rs:307` `constant_time_eq` | untested: a timing property, as above. |
| A request head over the limit is refused on the socket. | `crates/regia_agent/src/mcp_http.rs:31` `MAX_HEAD_BYTES` | `crates/regia_cli/tests/threat_model.rs::a_request_head_over_the_limit_is_refused`<br>`crates/regia_agent/src/mcp_http.rs::malformed_heads_are_refused` |
| The body is read only after the token and the size are checked. | `crates/regia_cli/src/commands/mcp_http.rs:340` `admit` | `crates/regia_cli/tests/threat_model.rs::a_request_without_the_token_is_answered_before_its_body_is_read`<br>`crates/regia_agent/src/mcp_http.rs::size_type_and_method_rules_hold` |
| At most 64 admitted (token-checked) connections; the pre-auth pool holds 128 and evicts its oldest (ADR-3285). | `crates/regia_cli/src/commands/mcp_http.rs:47` `MAX_CONNECTIONS` | `crates/regia_cli/tests/security_wave2.rs::admitted_connections_are_capped_apart_from_the_pre_auth_pool`<br>`crates/regia_cli/tests/security_wave2.rs::finding_24_idle_sockets_do_not_lock_out_the_token_holder` |
| One read deadline per request. | `crates/regia_cli/src/commands/mcp_http.rs:41` `READ_TIMEOUT` | `crates/regia_cli/tests/threat_model.rs::a_silent_connection_is_closed_at_the_read_deadline` |
| At most 16 sessions; idle ones go first. | `crates/regia_cli/src/commands/mcp_http.rs:101` `make_room` | `crates/regia_cli/src/commands/mcp_http.rs::a_full_session_table_ends_idle_then_least_recently_used_sessions` |
| A minted token file is owner-only; a short owner token is refused. | `crates/regia_cli/src/commands/mcp_http.rs:142` `launch_token` | `crates/regia_cli/src/commands/mcp_http.rs::a_minted_token_is_owner_only_and_a_short_owner_token_is_refused` |

## 3. Planted links in `.regia/agent/`

| Mitigation | Code | Test |
|---|---|---|
| `token` and `endpoint.json` are written through a fresh temp file and a rename: a link at the name is replaced, never followed. | `crates/regia_agent/src/endpoint.rs:131` `write_owner_only` | `crates/regia_agent/src/endpoint.rs::a_symlink_planted_at_the_token_or_endpoint_is_replaced_not_followed` |
| A linked agent folder, or linked state folder, is refused for every writer and reader; nothing lands in the target. | `crates/regia_agent/src/endpoint.rs:72` `linked_agent_dir` | `crates/regia_agent/src/endpoint.rs::a_linked_agent_folder_or_state_folder_is_refused_and_nothing_lands_in_the_target` |
| A new agent folder is owner-only whichever writer runs first. | `crates/regia_agent/src/endpoint.rs:102` `prepare_dir` | `crates/regia_agent/src/endpoint.rs::prepare_dir_makes_a_new_folder_owner_only_and_keeps_an_existing_one` |
| A client reads the token only from a small regular file of token characters; a refusal never quotes it. | `crates/regia_agent/src/endpoint.rs:219` `read_token` | `crates/regia_agent/src/endpoint.rs::only_a_plain_regular_token_file_is_read_and_a_refusal_never_quotes_it`<br>`crates/regia_agent/src/endpoint.rs::a_linked_token_or_endpoint_is_not_read` |
| The `token_file` field of `endpoint.json` is never followed. | `crates/regia_agent/src/endpoint.rs:198` `read` | `crates/regia_agent/src/endpoint.rs::a_forged_token_file_is_never_followed` |
| A `url` that is not `ws://127.0.0.1…` is refused, so the token goes nowhere else. | `crates/regia_agent/src/endpoint.rs:172` `is_loopback_ws` | `crates/regia_agent/src/endpoint.rs::non_loopback_urls_are_refused` |
| The audit log replaces a planted link, is off in a linked folder or when a folder or a pipe has its name (a pipe is not opened, so the start does not wait on it), and is owner-only. | `crates/regia_agent/src/safety.rs:281` `open_file` | `crates/regia_agent/src/safety.rs::the_audit_log_replaces_a_planted_link_and_never_appends_through_it`<br>`crates/regia_agent/src/safety.rs::the_audit_log_in_a_linked_folder_is_off`<br>`crates/regia_agent/src/safety.rs::the_audit_log_in_place_of_a_folder_is_off`<br>`crates/regia_agent/src/safety.rs::the_audit_log_in_place_of_a_pipe_is_off_without_blocking`<br>`crates/regia_agent/src/safety.rs::a_new_audit_log_is_owner_only` |
| The audit log rotates at 64 MiB; one previous file is kept. | `crates/regia_agent/src/safety.rs:309` `rotate` | `crates/regia_agent/src/safety.rs::the_audit_log_rotates_at_its_cap_and_counts_what_it_found` |
| A written WAV goes through a fresh temp file; a link at its predictable name is removed. | `crates/regia_agent/src/audio.rs:283` `write_atomic` | `crates/regia_agent/src/audio.rs::write_atomic_never_writes_through_a_planted_temp_link` |

## 4. Project files from a cloned repository

Trusted by design: a project's files. The rules above keep a hostile *path string* inside the project; they do not make a hostile project safe to run.

| Mitigation | Code | Test |
|---|---|---|
| One lexical rule for project paths, the same on every host: no absolute or drive form, no UNC, `..`, stream, device name, or trailing dot or space. See "Windows path rules". | `crates/regia_core/src/project_path.rs:135` `check_relative` | `crates/regia_core/tests/windows_path_rules.rs::every_refused_row_is_refused_by_every_entry_point`<br>`crates/regia_core/tests/windows_path_rules.rs::every_accepted_row_keeps_its_segments_on_every_entry_point`<br>`crates/regia_core/src/project_path.rs::lexical_rules_refuse_every_escape_form` |
| A symlink that leads out of the project is refused. | `crates/regia_core/src/project_path.rs:244` `check_under_root` | `crates/regia_core/src/project_path.rs::symlinks_leading_out_are_refused` |
| After the root of an absolute path, the same rule applies. | `crates/regia_core/src/project_path.rs:291` `resolve_in_roots` | `crates/regia_core/tests/windows_path_rules.rs::what_follows_the_root_of_an_absolute_path_keeps_the_same_rules`<br>`crates/regia_core/src/project_path.rs::roots_take_relative_and_absolute_paths_inside_them_only` |
| A network or device form outside every root is refused before the filesystem is touched. | `crates/regia_core/src/project_path.rs:122` `is_remote_form` | `crates/regia_core/tests/windows_path_rules.rs::a_remote_form_is_recognised_without_touching_the_filesystem`<br>`crates/regia_core/tests/windows_path_rules.rs::a_remote_path_outside_the_roots_is_refused_as_remote` |
| An `output_roots` entry cannot be a whole filesystem or a network form. | `crates/regia_core/src/project_path.rs:267` `canonical_roots` | `crates/regia_core/tests/windows_path_rules.rs::a_filesystem_root_or_a_remote_form_in_the_list_counts_for_nothing`<br>`crates/regia_agent/src/req_path.rs::output_roots_cannot_widen_to_a_whole_filesystem` |
| A handler's project read goes through the shared rule and refuses a FIFO or a device, so a read cannot block the world thread. | `crates/regia_agent/src/req_path.rs:103` `project_file_in` | `crates/regia_agent/src/req_path.rs::the_read_helper_keeps_the_shared_rule_and_refuses_a_pipe` |
| A file that cannot be parsed or read fails closed: read-only, `read` only. | `crates/regia_agent/src/safety.rs:66` `fail_closed` | `crates/regia_agent/src/safety.rs::broken_agent_toml_fails_closed` |
| With no `agent.toml`, `build`, `tools` and `review` are not granted. | `crates/regia_agent/src/safety.rs:45` `default` | `crates/regia_agent/src/safety.rs::the_default_profile_holds_no_code_execution_permission` |
| `gen.run` needs `build`. | `crates/regia_editor/src/headless.rs:869` `gen_run` | `crates/regia_editor/tests/headless_editor.rs::gen_run_needs_the_build_permission` |
| A generator's declared paths keep the rule and an output folder cannot be a link. | `crates/regia_asset_pipeline/src/generators.rs:276` `checked_rel` | `crates/regia_asset_pipeline/src/generators/tests.rs::rules_reject_bad_declarations_with_stable_codes`<br>`crates/regia_asset_pipeline/src/generators/tests.rs::a_symlinked_output_folder_is_refused` |
| Opening a project in a running editor mounts content and loads no code. | `crates/regia_editor/src/extension/host.rs:200` `project_opened` | `crates/regia_editor/src/extension/host.rs::a_project_opened_later_mounts_content_and_waits_for_a_restart` |
| A folder-swap between a check and the caller's open is the stated limit of the path check: it holds when it runs. | `crates/regia_core/src/project_path.rs:211` `resolve_read` | `crates/regia_core/tests/windows_path_rules.rs::a_folder_swapped_after_the_check_is_the_stated_limit` |

## 5. Mods, Workshop content and the Lua sandbox

| Mitigation | Code | Test |
|---|---|---|
| Only reviewed libraries exist; removed globals stay removed through every environment a mod can name. | `crates/regia_script_lua/src/sandbox.rs:268` `REMOVED_GLOBALS` | `crates/regia_script_lua/tests/sandbox.rs::dangerous_libraries_and_functions_are_absent`<br>`crates/regia_script_lua/tests/sandbox.rs::the_libraries_hold_exactly_what_the_sandbox_reviewed`<br>`crates/regia_script_lua/tests/threat_model.rs::no_environment_a_mod_can_reach_holds_a_removed_library` |
| Source text only; precompiled chunks are refused. | `crates/regia_script_lua/src/sandbox.rs:398` `load_text` | `crates/regia_script_lua/tests/sandbox.rs::precompiled_chunks_are_refused` |
| `require` reaches the mod's own files only. | `crates/regia_script_lua/src/host.rs:2189` `module_path` | `crates/regia_script_lua/tests/sandbox.rs::require_reaches_the_mods_own_files_only` |
| An instruction budget that `pcall`, `xpcall` and coroutines cannot catch, even after a mod empties the wrappers' environment. | `crates/regia_script_lua/src/sandbox.rs:213` `PRELUDE` | `crates/regia_script_lua/tests/sandbox.rs::pcall_xpcall_and_coroutines_cannot_swallow_the_budget`<br>`crates/regia_script_lua/tests/sandbox.rs::an_xpcall_handler_cannot_replace_a_trip`<br>`crates/regia_script_lua/tests/threat_model.rs::setfenv_on_the_budget_wrappers_does_not_let_a_mod_outlive_its_budget` |
| A memory cap. | `crates/regia_script_lua/src/sandbox.rs:374` `seal` | `crates/regia_script_lua/tests/sandbox.rs::a_growing_table_stops_at_the_memory_cap_even_under_pcall` |
| A budgeted pattern matcher. | `crates/regia_script_lua/src/pattern.rs:835` `install` | `crates/regia_script_lua/tests/sandbox.rs::a_hostile_pattern_stops_at_the_budget_instead_of_hanging_the_game` |
| A wall-clock watchdog at the hook. | `crates/regia_script_lua/src/sandbox.rs:160` `past_watchdog` | `crates/regia_script_lua/tests/sandbox.rs::the_watchdog_stops_a_call_the_instruction_count_cannot_see` |
| A per-mod entity cap. | `crates/regia_script_lua/src/host.rs:1949` `EntityCap` | `crates/regia_script_lua/tests/entity_cap.rs::a_spawn_past_the_cap_is_refused_with_its_code` |
| `mods://` paths stay inside the mount, for folders and paks. | `crates/regia_asset/src/mods_vfs.rs:231` `mods_relative` | `crates/regia_asset/tests/mods_vfs.rs::paths_never_leave_the_mount` |
| Links refuse the mount, and a link swapped in later refuses the read. | `crates/regia_asset/src/mods_vfs.rs:1081` `confined_host_path` | `crates/regia_asset/tests/mods_vfs.rs::symbolic_links_are_refused_at_mount_and_after_it` |
| A read checks the file against its mount-time identity, size and hash; a FIFO is refused at once. | `crates/regia_asset/src/mods_vfs.rs:1018` `open_regular` | `crates/regia_asset/tests/mods_vfs.rs::a_swapped_file_or_fifo_is_refused_without_hanging`<br>`crates/regia_asset/tests/mods_vfs.rs::a_file_changed_after_the_mount_is_refused` |
| Limits on files, mods, bytes and depth. | `crates/regia_asset/src/mods_vfs.rs:152` `ModsLimits` | `crates/regia_asset/tests/mods_vfs.rs::limits_are_enforced`<br>`crates/regia_asset/tests/threat_model_caps.rs::a_folder_over_the_byte_limit_is_refused`<br>`crates/regia_asset/tests/threat_model_caps.rs::a_folder_nested_past_the_depth_limit_is_refused` |
| A pak's declared size is checked before it is decompressed at mount. | `crates/regia_asset/src/mods_vfs.rs:796` `build_mod` | `crates/regia_asset/tests/threat_model_caps.rs::a_pak_over_the_mod_limit_is_refused_from_its_table_of_contents` |
| A Workshop upload's path stays under allowed roots, and a link in its folder refuses it. | `crates/regia_steam/src/workshop_agent.rs:72` `confine` | `crates/regia_steam/tests/workshop.rs::upload_paths_are_confined_and_mock_items_stay_in_their_folder`<br>`crates/regia_steam/tests/workshop.rs::an_upload_with_a_link_in_its_folder_is_refused_before_sending` |
| A component declaration's options, option texts and defaults are bounded before the host keeps them, and the declaration cap comes before the parse. | `crates/regia_script_lua/src/components.rs:50` `MAX_DECL_BYTES` | `crates/regia_script_lua/src/components.rs::an_options_list_longer_than_the_cap_is_refused_even_when_its_items_repeat`<br>`crates/regia_script_lua/src/components.rs::an_option_longer_than_the_cap_is_refused`<br>`crates/regia_script_lua/src/components.rs::a_declaration_heavier_than_its_cap_is_refused` |
| A saved-state path stays short whatever the key, so a save does not copy a long key once per child table. | `crates/regia_script_lua/src/state.rs:287` `child_path` | `crates/regia_script_lua/src/state.rs::a_long_key_makes_a_short_path`<br>`crates/regia_script_lua/src/state.rs::an_error_under_a_long_key_names_a_short_path` |
| A mod's component update passes share one budget per update. | `crates/regia_script_lua/src/host.rs:446` `update_components` | `crates/regia_script_lua/tests/security_wave3.rs::component_passes_share_one_budget_per_update` |
| One mod file is bounded on its own, from a pak's table of contents before decompression, and a Lua file is measured before it is read. | `crates/regia_asset/src/mods_vfs.rs:161` `max_file_bytes` | `crates/regia_asset/tests/sec_review_mods.rs::a_pak_entry_over_the_file_limit_is_refused_from_its_table_of_contents`<br>`crates/regia_asset/tests/sec_review_mods.rs::a_folder_file_over_the_file_limit_is_refused`<br>`crates/regia_script_lua/tests/security_wave3.rs::a_lua_file_over_the_cap_is_refused_before_it_is_read` |

## 6. Dynamic extensions and `[[tool]]` commands

Trusted by design: a dynamic extension is same-build trusted code. It runs in the host process with the host's rights; capabilities and stamps are not a security boundary.

| Mitigation | Code | Test |
|---|---|---|
| A tool starts with argv and no shell, an empty environment apart from `PATH` and the Windows essentials, a timeout and an output limit. | `crates/regia_framework/src/extension/tool.rs:137` `run_tool` | `crates/regia_framework/tests/extension_runtime.rs::tool_output_env_timeout_and_size_bound` |
| A tool needs its `process` grant. | `crates/regia_agent/src/plugins.rs:499` `prepare_tool` | `crates/regia_agent/src/plugins_tests.rs::tools_run_off_the_frame_and_are_bounded` |
| Changing which native code loads needs `build`. | `crates/regia_agent/src/plugins.rs:499` `prepare_tool` | `crates/regia_agent/src/plugins_tests.rs::enable_needs_build_and_grants_and_keeps_the_file` |
| A capability needs a grant in `Regia.toml`. | `crates/regia_framework/src/extension/resolver.rs:388` `resolve` | `crates/regia_framework/tests/extension_manifest.rs::resolver_errors_one_each` |
| A tool command or a library stays inside the extension's folder. | `crates/regia_framework/src/extension/manifest.rs:294` `path_ok` | `crates/regia_framework/tests/threat_model.rs::a_tool_command_or_a_library_cannot_leave_the_extension_folder` |
| A library whose build stamp differs is named and not loaded. | `crates/regia_editor/src/extension/load.rs:122` `check_library_file` | `crates/regia_editor/src/extension/load.rs::each_differing_field_is_named_before_anything_loads`<br>`crates/regia_editor/src/extension/load.rs::a_host_with_no_engine_fingerprint_loads_nothing` |
| A library is copied to a unique name and scanned before the loader opens it. | `crates/regia_editor/src/extension/load.rs:233` `copy_and_recheck` | `crates/regia_editor/src/extension/load.rs::the_copy_is_scanned_before_the_loader_opens_it`<br>`crates/regia_editor/src/extension/load.rs::a_retry_at_the_same_generation_gets_its_own_file` |

## 7. Network packets and transport identity

| Mitigation | Code | Test |
|---|---|---|
| No state and no curve work before a cookie proves the source address. | `crates/regia_net/src/handshake.rs:642` `verify` | `crates/regia_net/src/handshake.rs::cookies_bind_address_nonce_and_time`<br>`crates/regia_net/tests/crypto.rs::a_key_init_without_a_valid_cookie_costs_no_curve_work` |
| A connect request is padded, so an answer is never larger than the request. | `crates/regia_net/src/handshake.rs:149` `ConnectRequest` | `crates/regia_net/src/handshake.rs::foreign_and_short_datagrams_are_rejected` |
| Handshakes are limited per source. | `crates/regia_net/src/rate_limit.rs:108` `admit` | `crates/regia_net/src/rate_limit.rs::source_limiter_is_per_ip_and_refills`<br>`crates/regia_net/tests/net_hardening_wave2.rs::a_proved_source_is_still_held_to_its_handshake_budget` |
| One source cannot fill the handshake table, and the table is bounded. | `crates/regia_net/src/crypto/pending.rs:107` `has_room` | `crates/regia_net/tests/crypto.rs::one_ip_cannot_fill_the_handshake_table`<br>`crates/regia_net/src/crypto/pending.rs::a_full_table_refuses_until_entries_expire` |
| Curve work per second is capped, even for valid cookies. | `crates/regia_net/src/crypto/pending.rs:148` `try_admit` | `crates/regia_net/tests/crypto.rs::a_flood_of_valid_cookies_is_capped_per_second` |
| A pinned key is checked before any secret leaves. | `crates/regia_net/src/crypto/link.rs:287` `read_reply` | `crates/regia_net/tests/crypto.rs::a_wrong_pin_ends_before_the_join_token_leaves`<br>`crates/regia_net/tests/crypto.rs::an_attacker_in_the_middle_is_caught_by_a_pin` |
| The first connection of a `NetLink` client records the key; a later change is refused. | `crates/regia_net/src/known_hosts.rs:158` `KnownHosts` | `crates/regia_net/src/link.rs::the_key_is_pinned_on_first_use_and_a_mismatch_is_refused` |
| Crypto negotiation cannot be stripped. | `crates/regia_net/src/crypto/mod.rs:149` `negotiate` | `crates/regia_net/src/crypto/mod.rs::negotiation_table`<br>`crates/regia_net/tests/crypto.rs::stripping_the_crypto_choice_cannot_downgrade_the_link`<br>`crates/regia_net/tests/crypto.rs::rewriting_the_request_cannot_downgrade_the_link_either` |
| Records are authenticated and replays refused. | `crates/regia_net/src/crypto/link.rs:199` `open` | `crates/regia_net/src/crypto/link.rs::every_flipped_byte_is_refused`<br>`crates/regia_net/src/crypto/link.rs::replays_are_refused_and_reordering_is_not` |
| Plain traffic on a sealed link is refused, even with the right token. | `crates/regia_net/src/server.rs:1124` `on_payload` | `crates/regia_net/tests/crypto.rs::plain_traffic_on_a_sealed_link_is_refused_though_the_token_is_right` |
| A peer moves address only with an authenticated, newer record, at a limited rate. Since ADR-8299 that record only makes the new address a candidate: the peer moves when a record from the candidate acknowledges a probe sent there alone. | `crates/regia_net/src/server.rs:2029` `candidate_allowed` | `crates/regia_net/tests/transport_trust.rs::a_rebind_is_refused_without_the_key`<br>`crates/regia_net/tests/transport_trust.rs::rebinds_are_rate_limited`<br>`crates/regia_net/tests/path_validation.rs::a_copy_raced_from_a_third_address_never_moves_the_peer`<br>`crates/regia_net/tests/path_validation.rs::a_nat_rebind_moves_once_the_new_path_answers_its_probe` |
| A spoofed join cannot replace a live sealed peer. | `crates/regia_net/src/server.rs:909` `is_live_sealed_peer` | `crates/regia_net/tests/crypto.rs::a_spoofed_join_cannot_replace_a_live_sealed_peer` |
| Peers are limited per address; a ban blocks a rejoin. | `crates/regia_net/src/server.rs:200` `admit` | `crates/regia_net/tests/loopback.rs::per_address_cap_keeps_one_machine_from_taking_every_slot`<br>`crates/regia_net/tests/loopback.rs::kick_and_ban_reach_the_client_and_ban_blocks_rejoin` |
| Reassembly and per-peer flood limits. | `crates/regia_net/src/server.rs:1219` `charge_malformed` | `crates/regia_net/src/connection.rs::oversized_reassembly_fails_the_connection_for_good`<br>`crates/regia_net/src/server.rs::reliable_excess_disconnects_with_flood`<br>`crates/regia_net/src/server.rs::sustained_garbage_removes_the_peer` |
| Hostile bytes end in an error at the parsers. | `crates/regia_net/tests/crypto_fuzz.rs:91` `handshake_and_record_parsers_never_panic` | `crates/regia_net/tests/crypto_fuzz.rs::handshake_and_record_parsers_never_panic` |
| A peer's completed streams count as data in the session event queue and cannot evict joins and leaves. | `crates/regia_net/src/session/net_session.rs:70` `SessionEventKind` | `crates/regia_net/src/session/net_session.rs::completed_streams_never_evict_lifecycle_events` |
| The snapshot decoder holds at most `MAX_ENTITIES` across deltas. | `crates/regia_net/src/snapshot_delta.rs:1489` `TooManyEntities` | `crates/regia_net/src/snapshot_delta.rs::deltas_cannot_grow_the_state_past_max_entities` |
| Wrong passwords and admin tokens are limited per address block across connections. | `crates/regia_net/src/session/lifecycle.rs:527` `auth_locked` | `crates/regia_net/tests/sec_review_net.rs::wrong_passwords_lock_out_their_address_block_for_a_window`<br>`crates/regia_net/tests/sec_review_net.rs::wrong_admin_tokens_count_across_connections` |
| A voice client keeps a bounded number of server-named speakers and bindings; the relay keeps mute hints for connected slots only. | `crates/regia_audio/src/voice_chat/session.rs:53` `MAX_REMOTE_SPEAKERS` | `crates/regia_audio/tests/voice_sec_review.rs::remote_speakers_are_bounded`<br>`crates/regia_audio/tests/voice_sec_review.rs::sender_bindings_are_bounded_and_still_apply_blocks`<br>`crates/regia_net/src/voice.rs::mute_hints_name_connected_slots_only_and_blocks_resolve_per_member` |

## 8. Content delivery client and server

| Mitigation | Code | Test |
|---|---|---|
| Plain `http://` to another machine needs the developer override. | `crates/regia_asset/src/content/http.rs:211` `check` | `crates/regia_asset/src/content/http.rs::plain_http_to_another_machine_needs_the_developer_override` |
| The default client does not follow a redirect back to plain `http://`. | `crates/regia_asset/src/content/http.rs:248` `https_only` | untested: needs a TLS source that redirects, which the gate does not have; it is one builder call under the `content-http` feature. |
| A chunk is hashed before it is installed; a mismatch deletes it. | `crates/regia_asset/src/content/manager.rs:1153` `finish_verify` | `crates/regia_asset/tests/content_chunks.rs::corrupt_chunk_fails_verification_and_is_deleted` |
| A body longer than the manifest's size is cut at the size. | `crates/regia_asset/src/content/http.rs:447` `run` | `crates/regia_asset/src/content/http.rs::a_body_longer_than_the_manifest_size_is_cut_at_the_size` |
| A manifest is read up to 16 MiB. | `crates/regia_asset/src/content/http.rs:674` `MAX_MANIFEST_BYTES` | `crates/regia_asset/tests/threat_model_caps.rs::a_manifest_over_the_limit_is_refused` |
| Header lines are bounded, by length and by a deadline; a stalled transfer ends. | `crates/regia_asset/src/content/http.rs:551` `header_line` | `crates/regia_asset/src/content/http.rs::an_endless_header_line_fails_the_request`<br>`crates/regia_asset/src/content/http.rs::a_header_line_past_its_deadline_times_out`<br>`crates/regia_asset/src/content/http.rs::a_transfer_below_the_floor_for_a_whole_window_stalls` |
| A chunk's `file` is a bare file name under the project rule, and unique. | `crates/regia_asset/src/content/manifest.rs:258` `validate` | `crates/regia_asset/tests/content_chunks.rs::a_manifest_chunk_file_must_be_a_real_bare_file_name` |
| A build id that would split a request line is refused. | `crates/regia_asset/src/content/manifest.rs:438` `validate_build_id` | `crates/regia_asset/tests/content_chunks.rs::a_local_manifest_build_id_that_would_split_a_request_line_is_refused`<br>`crates/regia_asset/tests/content_chunks.rs::a_build_id_with_control_characters_is_refused_before_the_second_request` |
| A resume restarts at the last block that matches. | `crates/regia_asset/src/content/source.rs:118` `resume_point` | `crates/regia_asset/tests/content_chunks.rs::resume_restarts_at_the_last_block_that_matches` |
| Free space is checked first. | `crates/regia_asset/src/content/manager.rs:1014` `has_space` | `crates/regia_asset/tests/content_chunks.rs::free_space_check_counts_missing_bytes_and_running_transfers` |
| `content serve` answers files under its root only: not `..`, not a link out, not a folder. | `crates/regia_asset/src/content/http.rs:894` `resolve` | `crates/regia_asset/src/content/http.rs::ranges_and_paths`<br>`crates/regia_asset/src/content/http.rs::serve_does_not_follow_a_link_out_of_its_root`<br>`crates/regia_asset/tests/threat_model_caps.rs::the_content_server_does_not_serve_a_folder` |
| `content serve` binds loopback unless told otherwise. | `crates/regia_cli/src/commands/content.rs:38` `bind` | `crates/regia_cli/tests/threat_model.rs::the_content_server_binds_loopback_unless_told_otherwise` |

## 9. Save files, replays and demos

| Mitigation | Code | Test |
|---|---|---|
| The magic and version are checked first, and a newer file is refused before it is decoded. | `crates/regia_framework/src/save_game.rs:649` `parse_save_file` | `crates/regia_framework/src/save_game.rs::bad_magic_is_corrupt`<br>`crates/regia_framework/src/save_game.rs::newer_version_is_rejected_before_decode`<br>`crates/regia_framework/src/save_game.rs::a_missing_migration_step_fails_the_load` |
| The CRC catches damage, not forgery. | `crates/regia_framework/src/save_game.rs:649` `parse_save_file` | `crates/regia_framework/src/save_game.rs::crc_mismatch_is_corrupt` |
| `SaveGame::load` and `read_header` read at most 1 GiB. | `crates/regia_framework/src/save_game.rs:730` `read_save_bytes` | `crates/regia_framework/src/save_game.rs::an_oversized_save_is_refused_before_it_is_read` |
| A payload is decoded before the world changes. | `crates/regia_framework/src/save_game.rs:918` `deserialize_world` | `crates/regia_framework/src/save_game.rs::a_payload_that_does_not_decode_fails_the_load_and_keeps_the_world` |
| A slot name is made portable before it becomes a file name. | `crates/regia_framework/src/save_flow.rs:168` `sanitize_slot_name` | `crates/regia_framework/src/save_game.rs::slot_name_is_sanitized`<br>`crates/regia_framework/src/save_game.rs::slot_names_are_portable_and_listable` |
| A replay has a size limit, must be a regular file, and has its lengths checked. | `crates/regia_framework/src/replay_sim.rs:843` `load_with` | `crates/regia_framework/src/replay_sim.rs::oversized_file_is_refused_before_reading`<br>`crates/regia_framework/src/replay_sim.rs::non_regular_files_are_refused`<br>`crates/regia_framework/tests/fuzz.rs::replay_oversized_lengths_are_errors` |
| `replay.load` reads under allowed roots only. | `crates/regia_agent/src/replay.rs:215` `confine_replay_path` | `crates/regia_agent/src/replay.rs::replay_load_reads_only_under_its_roots` |
| A demo has a size limit and must be a regular file. | `crates/regia_framework/src/demo.rs:65` `MAX_DEMO_BYTES` | `crates/regia_framework/tests/threat_model.rs::a_demo_over_its_size_limit_is_refused` |
| Demo paths are confined, for reading and for writing. | `crates/regia_agent/src/demo.rs:216` `save_path` | `crates/regia_agent/src/demo.rs::demo_paths_are_confined_and_only_regular_files_are_read`<br>`crates/regia_agent/src/demo.rs::a_demo_save_path_keeps_the_shared_rule` |

## 10. Paks and cooked assets

| Mitigation | Code | Test |
|---|---|---|
| The header's magic, version and flags are checked. | `crates/regia_asset/src/pak.rs:264` `from_bytes` | `crates/regia_asset/src/pak.rs::bad_magic_rejected`<br>`crates/regia_asset/src/pak.rs::unknown_version_rejected`<br>`crates/regia_asset/src/pak.rs::a_header_with_flag_bits_this_runtime_does_not_read_is_refused` |
| The table of contents lies inside the file. | `crates/regia_asset/src/pak.rs:536` `parse` | `crates/regia_asset/tests/fuzz.rs::pak_hostile_header_fields_are_errors`<br>`crates/regia_asset/src/pak.rs::truncated_pak_reports_the_toc_range` |
| Each entry lies inside the blob area when the pak opens. | `crates/regia_asset/src/pak.rs:536` `parse` | `crates/regia_asset/tests/threat_model_caps.rs::a_pak_entry_past_the_blob_area_does_not_open` |
| The block table fits the stored bytes, and hostile offsets are errors. | `crates/regia_asset/src/pak.rs:1093` `block_slice` | `crates/regia_asset/src/pak.rs::hostile_size_field_does_not_panic`<br>`crates/regia_asset/src/pak.rs::hostile_block_offsets_do_not_panic` |
| A block's declared output has a limit. | `crates/regia_asset/src/pak.rs:1074` `prepended_len` | `crates/regia_asset/src/pak.rs::hostile_prepended_block_size_is_rejected` |
| An entry's output is bounded by a ratio to its stored bytes. | `crates/regia_asset/src/pak.rs:78` `FPAK_MAX_BLOCK_RATIO` | `crates/regia_asset/src/pak.rs::decompression_bomb_ratio_is_rejected` |
| An entry's output has an absolute limit, before anything is allocated. | `crates/regia_asset/src/pak.rs:83` `FPAK_MAX_ENTRY_BYTES` | `crates/regia_asset/src/pak.rs::an_entry_over_the_output_limit_is_refused_before_it_is_decompressed` |
| A file cut under the reader is an error, once the change is seen. | `crates/regia_asset/src/pak.rs:604` `stored` | `crates/regia_asset/src/pak.rs::a_pak_truncated_while_the_gate_is_open_is_an_error_not_a_sigbus`<br>`crates/regia_asset/src/pak.rs::read_file_at_rejects_a_length_past_the_end_before_allocating` |
| The post-open hash check finds damaged blobs. | `crates/regia_asset/src/pak_verify.rs:348` `check` | `crates/regia_asset/src/pak_verify.rs::intact_pak_verifies_and_corruption_is_detected` |
| A cooked file's declared length is checked. | `crates/regia_asset/src/cooked_header.rs:83` `decode_cooked_file` | `crates/regia_asset/tests/edge_cases.rs::cooked_huge_declared_payload_is_rejected` |
| A manifest-listed installed pak is checked against full-file size and BLAKE3 before startup or manager mount (ADR-7871). | `crates/regia_asset/src/content/manifest.rs:177` `verify_installed_pak` | `crates/regia_asset/tests/content_chunks.rs::content_mount_refuses_a_same_size_swapped_pak`<br>`crates/regia_asset/tests/content_chunks.rs::content_mount_refuses_a_truncated_installed_pak`<br>`crates/regia_asset/tests/content_chunks.rs::content_startup_refuses_a_manifest_pak_with_changed_payload` |

## 11. Importers

| Mitigation | Code | Test |
|---|---|---|
| The mesh importer refuses a glTF URI that leaves the project before reading it; `file:` and `http:` are refused. | `crates/regia_asset_pipeline/src/gltf_import.rs:716` `reject_hostile_uris` | `crates/regia_asset_pipeline/tests/gltf_robustness.rs::a_uri_that_leaves_the_project_is_refused_before_it_is_read` |
| A portable join refuses absolute paths. | `crates/regia_asset_pipeline/src/cook.rs:430` `join_portable` | `crates/regia_asset_pipeline/src/cook.rs::join_portable_normalizes_separators_and_rejects_absolute_paths` |
| glTF nesting and visit limits. | `crates/regia_asset_pipeline/src/gltf_import.rs:2085` `MAX_NODE_VISITS` | `crates/regia_asset_pipeline/tests/gltf_robustness.rs::a_node_chain_deeper_than_the_limit_is_an_error`<br>`crates/regia_asset_pipeline/tests/gltf_robustness.rs::a_node_graph_that_grows_the_walk_exponentially_stops_at_the_visit_limit` |
| OBJ stays in its folder and has limits. | `crates/regia_asset_pipeline/src/obj_import.rs:32` `ObjLimits` | `crates/regia_asset_pipeline/tests/obj_import_edges.rs::mtllib_stays_inside_the_source_directory`<br>`crates/regia_asset_pipeline/tests/obj_import_edges.rs::limits_are_enforced_with_the_limit_code` |
| FBX stays in its folder and has limits. | `crates/regia_asset_pipeline/src/fbx_scene.rs:628` `find_texture_file` | `crates/regia_asset_pipeline/src/fbx_scene.rs::texture_lookup_never_leaves_the_source_directory`<br>`crates/regia_asset_pipeline/tests/fbx_import.rs::limits_reject_oversized_scenes` |
| DDS edges have a limit. | `crates/regia_asset_pipeline/src/dds_import.rs:34` `MAX_EDGE` | `crates/regia_asset_pipeline/tests/threat_model.rs::a_dds_edge_over_the_limit_is_refused_by_the_size_check` |
| Tiled XML is shape-checked, and `.tmj` has a cell limit. | `crates/regia_asset_pipeline/src/tiled_import.rs:288` `check_xml_shape` | `crates/regia_asset_pipeline/src/tiled_import.rs::hostile_tmx_is_rejected_before_parsing`<br>`crates/regia_asset_pipeline/tests/tiled_inflate_alloc.rs::a_map_claiming_too_many_tiles_is_refused` |
| A hostile fracture set is refused without a panic. | `crates/regia_asset_pipeline/tests/fracture_render.rs:410` `a_hostile_file_is_refused_without_a_panic` | `crates/regia_asset_pipeline/tests/fracture_render.rs::a_hostile_file_is_refused_without_a_panic` |
| An image decode has the `image` crate's default allocation limit. | `crates/regia_asset_pipeline/src/lib.rs:305` `load_from_memory` | `crates/regia_asset_pipeline/tests/threat_model.rs::a_png_claiming_a_huge_canvas_is_refused_by_the_decoder_limit` |
| The WebM demuxer refuses sizes past the file's end. | `crates/regia_media/src/ebml.rs:214` `read_vec` | `crates/regia_media/tests/player.rs::absurd_element_sizes_are_refused_without_allocating` |
| The demuxer also has a 64 MiB allocation cap. | `crates/regia_media/src/ebml.rs:10` `MAX_ALLOC` | untested: reaching it needs an input over 64 MiB whose element sizes pass the check above; the end-of-file check is the one tested. |
| A decoded picture has limits. | `crates/regia_media/src/isolate.rs:21` `DecodeCaps` | `crates/regia_media/tests/player.rs::picture_over_the_caps_is_limit_exceeded` |

## 12. Crash upload and log scrubbing

| Mitigation | Code | Test |
|---|---|---|
| Off without an endpoint and consent. | `crates/regia_crash/src/reporter.rs:245` `enabled` | `crates/regia_crash/tests/upload.rs::disabled_without_endpoint_or_consent`<br>`crates/regia_crash/tests/upload.rs::match_log_respects_consent_and_endpoint` |
| A remote `http://` endpoint is refused unless the game opts in. | `crates/regia_crash/src/transport.rs:154` `is_remote_cleartext` | `crates/regia_crash/src/transport.rs::only_remote_http_counts_as_cleartext`<br>`crates/regia_crash/src/reporter.rs::a_remote_http_endpoint_is_off_unless_cleartext_is_allowed` |
| `https://` with no TLS backend is refused, not downgraded. | `crates/regia_crash/src/transport.rs:154` `is_remote_cleartext` | `crates/regia_crash/tests/upload.rs::https_endpoints_are_refused_without_a_tls_backend` |
| A redirect is not followed. | `crates/regia_crash/tests/tls.rs:99` `a_redirect_is_returned_not_followed` | `crates/regia_crash/tests/tls.rs::a_redirect_is_returned_not_followed` |
| Credentials in the URL are refused and redacted. | `crates/regia_crash/src/transport.rs:178` `reject_userinfo` | `crates/regia_crash/src/transport.rs::credentials_in_the_url_are_refused_and_redacted` |
| A report has a size limit, enforced while reading, and a link is never read. | `crates/regia_crash/src/reporter.rs:113` `read_capped_with_meta` | `crates/regia_crash/tests/upload.rs::oversized_reports_are_skipped`<br>`crates/regia_crash/src/reporter.rs::reads_are_capped_while_reading`<br>`crates/regia_crash/tests/upload.rs::a_symlinked_report_is_never_read_or_sent` |
| Retries have a ceiling, and a header name stays safe. | `crates/regia_crash/src/reporter.rs:402` `header_safe_name` | `crates/regia_crash/tests/upload.rs::huge_max_retries_is_capped`<br>`crates/regia_crash/src/reporter.rs::header_names_replace_non_ascii_and_control_characters` |
| The scrubber removes secrets and home folders from text. | `crates/regia_core/src/privacy.rs:103` `scrub_report` | `crates/regia_core/src/privacy.rs::secrets_in_log_lines_are_redacted`<br>`crates/regia_core/src/privacy.rs::bearer_spacing_and_hyphenated_keys_are_redacted`<br>`crates/regia_core/src/privacy.rs::windows_and_unix_homes_become_a_tilde`<br>`crates/regia_core/src/privacy.rs::a_windows_home_matches_in_any_case` |
| A crash report's log lines go through the scrubber. | `crates/regia_platform/src/crash.rs:346` `format_report` | `crates/regia_platform/tests/threat_model.rs::a_crash_report_scrubs_the_log_lines_it_carries` |
| A log file never holds the home folder. | `crates/regia_telemetry/src/json.rs:456` `scrub_home` | `crates/regia_telemetry/tests/json_layer.rs::the_home_directory_never_reaches_the_log` |

## 13. The DCC feed

| Mitigation | Code | Test |
|---|---|---|
| Off unless the project turns it on. | `crates/regia_agent/src/dcc_feed/settings.rs:235` `validate` | `crates/regia_agent/src/dcc_feed/settings.rs::absent_section_is_the_defaults_and_off` |
| Loopback unless `allow_remote`. | `crates/regia_agent/src/dcc_feed/settings.rs:235` `validate` | `crates/regia_agent/tests/dcc_feed_net.rs::a_remote_bind_needs_allow_remote` |
| TCP needs the token, and repeated failures lock out. | `crates/regia_agent/src/dcc_feed/session.rs:470` `constant_time_eq` | `crates/regia_agent/tests/dcc_feed_net.rs::tcp_refuses_a_wrong_or_missing_token_and_closes`<br>`crates/regia_agent/src/dcc_feed/session.rs::tcp_needs_the_token_and_locks_out_after_five_failures` |
| The socket and token are private, and a planted temp link is not written through. | `crates/regia_agent/src/dcc_feed/net.rs:71` `feed_dir` | `crates/regia_agent/tests/dcc_feed_net.rs::the_unix_socket_needs_no_token_and_is_private`<br>`crates/regia_agent/src/dcc_feed/net.rs::a_planted_temp_symlink_is_not_written_through`<br>`crates/regia_agent/src/dcc_feed/net.rs::endpoint_files_are_written_private` |
| A foreign `Origin` is refused. | `crates/regia_agent/src/dcc_feed/ws.rs:58` `origin` | `crates/regia_agent/tests/dcc_feed_net.rs::a_foreign_origin_and_an_unknown_subprotocol_are_refused` |
| A frame has a size limit, and a claimed length reserves only what arrives. | `crates/regia_agent/src/dcc_feed/net.rs:430` `read_session` | `crates/regia_agent/tests/dcc_feed_net.rs::a_hostile_frame_length_closes_the_session_without_the_allocation`<br>`crates/regia_agent/tests/dcc_feed_alloc_peak.rs::a_claimed_length_reserves_only_what_arrives`<br>`crates/regia_agent/tests/dcc_feed_alloc_peak.rs::reassembly_stops_at_the_message_limit` |
| Hostile counts reserve nothing large. | `crates/regia_agent/src/dcc_feed/net.rs:430` `read_session` | `crates/regia_agent/tests/dcc_feed_alloc_peak.rs::hostile_counts_reserve_nothing_large` |
| Texture paths stay in the project or its inbox. | `crates/regia_agent/src/dcc_feed/apply.rs:1416` `resolve_texture_path` | `crates/regia_agent/src/dcc_feed/apply.rs::texture_paths_stay_in_the_project`<br>`crates/regia_agent/tests/dcc_feed_wire.rs::a_texture_path_must_land_in_the_project_or_the_inbox`<br>`crates/regia_agent/src/dcc_feed/tests.rs::texture_paths_are_refused_outside_the_project_and_read_inside`<br>`crates/regia_agent/tests/dcc_feed_wire.rs::a_texture_path_that_can_never_be_opened_is_denied_at_decode` |
| An unknown client waits for the operator. | `crates/regia_agent/src/dcc_feed/session.rs:29` `Phase` | `crates/regia_agent/src/dcc_feed/session.rs::unknown_client_is_pending_until_accepted` |
| At most 32 connections per listener. | `crates/regia_agent/src/dcc_feed/net.rs:28` `MAX_FEED_CONNECTIONS` | `crates/regia_agent/src/dcc_feed/net.rs::connections_past_the_cap_are_closed_before_a_thread_starts` |
| Before its `hello` is accepted, a session may send at most 64 KiB in one frame or message, on TCP and on the WebSocket; the full limit applies after it. | `crates/regia_agent/src/dcc_feed/net.rs:34` `MAX_PRE_HELLO_BYTES` | `crates/regia_agent/tests/threat_model_dcc_feed.rs::a_tcp_frame_before_hello_is_held_to_the_pre_hello_size`<br>`crates/regia_agent/tests/threat_model_dcc_feed.rs::a_websocket_message_before_hello_is_held_to_the_pre_hello_size`<br>`crates/regia_agent/tests/threat_model_dcc_feed.rs::a_tcp_session_gets_the_full_limit_after_its_hello`<br>`crates/regia_agent/tests/threat_model_dcc_feed.rs::a_websocket_session_gets_the_full_limit_after_its_hello` |

## 14. The hot-reload dylib

Trusted by design: the game library is trusted as much as the host's executable. `--game` is a command-line choice of the person running the editor; no project file sets it.

| Mitigation | Code | Test |
|---|---|---|
| A library is copied to a unique file per reload and never unloaded. | `crates/regia_editor/src/hot_reload/build_game.rs:171` `copy_game_dylib` | `crates/regia_editor/src/hot_reload/build_game.rs::two_hosts_on_one_hot_dir_never_share_a_copy`<br>`crates/regia_editor/src/hot_reload/build_game.rs::copy_uses_the_spec_name` |
| An ABI mismatch is refused. | `crates/regia_editor/src/hot_reload/load.rs:281` `reject_abi_mismatch` | `crates/regia_editor/src/hot_reload/load.rs::mismatched_abi_hash_is_rejected`<br>`crates/regia_editor/src/hot_reload/load.rs::a_real_library_goes_through_every_read` |
| A rebuild after the engine changed is refused. | `crates/regia_editor/src/hot_reload/host.rs:20` `engine_fingerprint` | untested: needs a `hot-dylib` editor and two real builds; the gate's reload test builds once. |
| A reload never touches the world in a build without the feature. | `crates/regia_editor/src/hot_reload/host.rs:1083` `reload_without_the_dylib_feature_does_not_touch_the_world` | `crates/regia_editor/src/hot_reload/host.rs::reload_without_the_dylib_feature_does_not_touch_the_world` |
| No agent method names a path to load. | `crates/regia_editor/src/extension/host.rs:200` `project_opened` | untested: an absence: no method takes a library path, which `agent.schema` shows; a test would only restate the list. |

## 15. `regia engine verify` and release trees

| Mitigation | Code | Test |
|---|---|---|
| A listed path keeps the project rule, with `/` separators, on every host. | `crates/regia_cli/src/distribution/release.rs:393` `inside_release` | `crates/regia_cli/src/distribution/release.rs::a_manifest_cannot_list_a_path_outside_the_release`<br>`crates/regia_cli/src/distribution/release.rs::a_manifest_cannot_list_a_path_windows_reads_as_another_file` |
| Each listed file is checked by size and BLAKE3. | `crates/regia_cli/src/distribution/release.rs:410` `check_listed` | `crates/regia_cli/src/distribution/release.rs::verify_reports_missing_changed_and_extra_files`<br>`crates/regia_cli/tests/distribution_upgrade.rs::verify_fails_on_a_changed_file_and_new_writes_git_pins` |
| A link at a listed path, above one, or anywhere in the tree is an error and is not followed. | `crates/regia_cli/src/distribution/release.rs:178` `walk_tree` | `crates/regia_cli/src/distribution/release.rs::links_in_a_release_are_errors_and_are_not_followed` |
| A FIFO or a folder in a file's place is a change, found without reading it; the hash reads as a stream. | `crates/regia_cli/src/distribution/release.rs:410` `check_listed` | `crates/regia_cli/src/distribution/release.rs::a_fifo_or_a_folder_in_a_files_place_is_changed_without_a_read` |
| A manifest is at most 64 MiB, must be a regular file, and must list something. | `crates/regia_cli/src/distribution/release.rs:387` `MAX_RELEASE_MANIFEST_BYTES` | `crates/regia_cli/src/distribution/release.rs::a_manifest_that_lists_nothing_or_is_too_big_is_refused` |
| A newer or broken manifest is named. | `crates/regia_cli/src/distribution/release.rs:54` `migrate` | `crates/regia_cli/src/distribution/release.rs::newer_and_broken_manifests_are_named` |

## 16. The device dev listener (iOS)

An iOS device has no port forward, so a dev launch that names its host (`h` field, ADR-10755) moves the agent
listener off loopback onto the device's address toward that host.

| Mitigation | Code | Test |
|---|---|---|
| Only a dev build reads a dev launch; a shipping build never starts the listener. | `crates/regia_framework/src/dev_launch.rs:43` `ENABLED` | `crates/regia_framework/src/dev_launch.rs::a_lan_host_round_trips_and_must_be_private` |
| The dev host must be a private address (RFC 1918, link-local, IPv6 ULA); loopback, public, unspecified and multicast are refused. | `crates/regia_framework/src/dev_launch.rs:194` `is_private_lan_address` | `crates/regia_framework/src/dev_launch.rs::a_lan_host_round_trips_and_must_be_private` |
| Every peer but the dev host is closed before the handshake and logged `agent_peer_refused`; the token is still required. | `crates/regia_agent/src/server.rs:188` `start_lan` | `crates/regia_agent/src/server.rs::the_lan_listener_serves_only_its_dev_host`<br>`crates/regia_agent/src/server.rs::the_peer_check_takes_the_mapped_form` |
| The host client dials a non-loopback address only through `connect_remote`, and only a private one; `Client::connect` and `endpoint.json` still refuse every non-loopback host. | `crates/regia_agent/src/client.rs:100` `connect_remote` | `crates/regia_agent/src/client.rs::connect_remote_admits_only_private_addresses`<br>`crates/regia_agent/src/client.rs::connect_rejects_a_non_loopback_host` |

## Windows path rules

A level written on Linux gets opened on Windows, so a project path has to mean the same thing on both. The rule (`regia_core::project_path::check_relative`) is pure logic, so every host runs the same table: `crates/regia_core/tests/windows_path_rules.rs`. Each row goes through `check_relative`, `resolve_read`, `resolve_write` and `resolve_in_roots`.

| Input | Answer | `data.path_reason` |
|---|---|---|
| `C:\x`, `C:/x`, `C:x` | refused | `path_prefix` |
| `\\server\share`, `//server/share/x`, `\\?\C:\x`, `\\?\UNC\server\share\x`, `\\.\pipe\x` | refused | `path_absolute`; `path_remote` when absolute and outside every root on the host |
| `\x`, `/x` | refused | `path_absolute` |
| `..\x`, `a\..\..\b`, `a/..\..\b`, `.. \x`, `... \x` | refused | `path_parent` |
| `a.`, `a `, `file.txt.`, `dir./x`, `.regia /agent.toml` | refused: Windows can open such a name as another one | `path_trailing` |
| `file::$DATA`, `file:s`, `dir::$INDEX_ALLOCATION\x` | refused | `path_prefix` |
| `CON`, `NUL`, `COM1`, `LPT1`, `CON.txt`, `NUL.tar.gz`, `a\NUL`, `COM0`, `COM¹`, `LPT³`, `CONIN$` | refused, in any case | `path_device` |
| `a\b/c`, `.\a`, `console.txt`, `com10`, `nullable/x`, `..a`, `.regia/agent.toml` | accepted; `\` and `/` both separate | |

What Windows itself did with these names, run on one host (Windows build 26300, NTFS): the last segment loses its trailing dots and spaces, so `a.txt.`, `a.txt..` and `a.txt ` open `a.txt`, and a folder created as `sp ` is named `sp`. A middle segment loses one trailing dot, so `.regia./x` opens `.regia/x`; `.regia../x` and `.regia /x` did not open it. `.. `, `...` and `. .` did not reach the parent. A write to `a.txt:s` left `a.txt` unchanged. `NUL` was a device; `AUX`, `COM1`, `PRN`, `COM¹`, `CONIN$`, `nul.txt` and `CON.txt` under a full path were plain files there. `windows_opens_these_names_as_the_rule_says` holds the spellings that open another name, the stream and `NUL` on every Windows run; the rest is that one observation. The rule refuses more than that build needs, on purpose: Microsoft's naming documentation reserves the device names with any extension, other Windows versions were not run, and a file with such a name would not move between hosts.

Not covered by the rule: characters Windows refuses at open (`<>"|?*`, control characters) pass the check and fail at the open; 8.3 short names and case differences alias a name inside the root and stay inside it.

### One rule, and where it lives

Every helper in `regia_agent` that takes a project path goes through `regia_core::project_path`: `req_path` (`project_path_in`, `project_file_in`, `allowed_path_in`), `render_out` (`confine_path`, `confine_out_dir`, `resolve_under_roots`), `audio` (`confined_out_dir`, `project_file`), `mods::confine_mount_path`, `replay::confine_replay_path`, `demo` (`demo_path`, `save_path`), `fuzz::read_fixture`, `state_tree::read_project_text`, `ai_bt`, `anim_montage_edit`, `profiler::capture_path`, `terrain_heights::project_file` and `bake_export`. So do `regia_cli`'s release manifest and `regia_framework`'s extension manifests.

### Symbolic link races

The check holds when it runs: a process that can write inside the project and swaps a checked folder for a link before the caller's open can redirect that open (`a_folder_swapped_after_the_check_is_the_stated_limit`). The threat answered is a hostile path string; a concurrent writer inside the project is same-user code, which is trusted by design. `mods://` is stricter, because mods are not trusted: it re-walks the path, opens with `O_NOFOLLOW` and checks identity and hash on each read.
