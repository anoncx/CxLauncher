# MCP support for CxLauncher

Status: approved 2026-12-25

## Intent

Let Claude Code or any other agent that supports MCP create profiles, add mods, start the game with chosen arguments,
and read the log and the likely cause of a crash. It is for debugging and automated testing, for example "build my
mod, put the jar in a clean 1.21 profile, start it, tell me what broke".

## Goals

- Optional, and off until the user turns it on in Settings
- One command to set up, usable from any agent that can run a local MCP server
- Works with the launcher closed: the first tool call opens it
- The user sees what the agent does live in the normal window
- Every tool returns a real result or a clear error, never only a toast

## Non-goals

- Running without a launcher window
- More than one game at a time
- Clicking, typing or taking screenshots inside Minecraft
- Signing in, switching accounts or reading account data
- Changing global launcher settings

It would be a failure if an agent could delete the user's worlds, read a sign-in token, or lose profile edits.

## Approaches

| Approach | Trade-off |
| --- | --- |
| **A. `cxlauncher --mcp` relay (picked)** | Works with the launcher open or closed and needs one setup line. Costs a relay and a private local connection |
| B. HTTP server in the launcher | A little less code, but the launcher must already be open and a key has to be pasted into every agent |
| C. Windowless launcher | Best for build servers, but it means pulling the launch code out of the UI, and Minecraft needs a display anyway |

A was picked by the user. C stays possible later with the same tools.

## How it works

```
agent  <-- stdio, JSON-RPC -->  cxlauncher --mcp  <-- 127.0.0.1, token -->  CxLauncher window
```

**Relay.** `main.rs` branches on `--mcp` before any UI is created. The relay answers `initialize`, `ping` and
`tools/list` itself, so starting an agent never opens the launcher. Only `tools/call` is passed on. If no launcher
answers, the relay starts one with its standard streams detached and waits up to 30 seconds for it. If MCP is off in
`settings.json` it does not start anything and returns "Turn on MCP in CxLauncher under Settings". Only protocol
messages go to stdout.

The protocol is small enough to write with `serde_json`. An MCP SDK would bring an async runtime into a project that
has none. The current MCP specification (2026-07-28) has no handshake: each request names its protocol version. Older
agents still open with `initialize`, so the relay supports both.

**Launcher side.** When MCP is on, a thread listens on `127.0.0.1` with a port picked by the system. The port and a
random token are written to `mcp.json` in the data folder with `write_private`. The first message on a connection has
to carry the token, otherwise the connection is closed. The token comes from the system random source, not
`fastrand`. The file is removed on exit, and a stale file from a crash only leads to a failed connection.

If a second launcher window is opened, the first one keeps the server. Turning MCP off closes the listener and all
open connections.

Tool calls reach the app through the existing `later()` and answer over a channel, so the launcher stays the only
writer of `profiles.json`. Slow work runs in `background()`.

## Tools

| Tool | What it does |
| --- | --- |
| `launcher_status` | Idle, preparing with progress, or playing with pid, run time and ready flag. Also the last error, last exit code and selected profile |
| `list_profiles` | Id, name, Minecraft version, loader, and whether an agent made it |
| `get_profile` | Settings of one profile, its folder and its mods |
| `create_profile` | Name, Minecraft version, loader, loader version, memory, JVM arguments, server, CxVisuals on or off |
| `update_profile` | The same fields on an existing profile |
| `delete_profile` | Only profiles created over MCP |
| `list_minecraft_versions` | Releases, and snapshots when asked |
| `search_mods` | Modrinth search for a version and loader |
| `install_mods` | Modrinth ids or slugs, with their required dependencies |
| `add_mod_file` | Copies a local jar into the profile, for a build you are testing |
| `set_mod_enabled` | Turns a mod on or off without deleting it |
| `remove_mod` | Only in profiles created over MCP; elsewhere the agent can turn a mod off |
| `start_game` | Starts a profile. Extra JVM arguments, a world or a server can be given for this run only |
| `wait_for_game` | Waits for ready, exit, or a log line that matches a pattern, up to 50 seconds per call |
| `stop_game` | Stops the game or cancels the preparation |
| `read_log` | Log lines after a cursor, filtered by level or text |
| `diagnose` | Known crash causes, the last errors and the newest crash report of the last session |

`start_game` returns at once, because a first start can download for minutes. The agent then uses `wait_for_game`.

`start_game` selects the profile, exactly as pressing Play on its card does. It is refused while another game runs or
prepares. Changing the settings or mods of the running profile is refused as well. With no account, it returns an
error that asks the user to sign in, and does not open the sign-in sheet.

**Ready is a guess.** Today the launcher calls the game ready when a known log line appears or after 25 seconds. The
tools say which of the two it was, so a test does not take the timer for proof.

**Log cursor.** The console drops old lines and is cleared on each start. Each line gets a running number and each
start a session number. When lines were dropped before the agent read them, `read_log` says how many.

## Limits

- Pre-launch and post-exit commands, wrapper, environment variables and the Java path cannot be set over MCP. They
  start programs or change what Java runs. The tools report which of them a profile has, never their contents.
  Commands the user already put in a profile still run when an agent starts it
- JVM arguments and local jars are allowed because testing needs them. Both can run code with the user's permissions,
  and the Settings text says so
- Tokens are removed from all log output with `share::redact`. Home folder paths stay, since the agent needs them
- Profiles made over MCP get `source: "mcp"`. A copy the user makes of one loses the mark, so an agent cannot delete it

## Settings

```
AI AGENTS
  Allow AI agents (MCP)                                   [ off ]
  Agents on this PC can create profiles, add mods, start
  the game and read its log. Mods and Java arguments they
  add run with your permissions.

  Set up Claude Code                                      [ Copy ]
  Copies the command that adds CxLauncher.

  Other agents                                            [ Copy ]
  Copies the JSON entry most MCP apps use.
```

The two setup rows only show while MCP is on. The copied path is the AppImage path when running from one. A toast
names what an agent did, such as "Agent created Test 1.21". The README gets a section on setup and tools, and its
privacy part explains that the launcher sends nothing new, but an agent may send what it reads to its own provider.

## Code layout

- `src/mcp/relay.rs`: stdio, protocol, finding and starting the launcher
- `src/mcp/tools.rs`: tool names, descriptions and input schemas
- `src/mcp/link.rs`: `mcp.json`, token, listener and connections
- `src/app/agent.rs`: runs a tool against `App`
- `play`, `install_projects`, `save_profile` and `delete_profile` get a core that takes a profile id and returns a
  `Result`. The buttons call the same core and keep their toasts

## Testing

- Unit tests for protocol messages, unknown tools, bad input, token check, log cursor across trimming and restarts,
  and the limits above
- An end to end test on the existing fake game server that creates a profile, starts it, waits, and reads the log
- A manual run on a Windows release build with Claude Code, with the launcher open and closed

A throwaway test already showed that a Windows program built without a console can talk over piped stdio.

## Left to the builder

- Exact field names and wording of tool descriptions
- Whether a running relay gets in the way of the Windows installer during a self-update, and how to avoid it
