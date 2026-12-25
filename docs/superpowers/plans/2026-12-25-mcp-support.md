# MCP Support Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let any MCP agent create profiles, add mods, start Minecraft and read its log through `cxlauncher --mcp`.

**Architecture:** `cxlauncher --mcp` is a small relay that speaks MCP on stdio and answers everything except `tools/call` itself. Each tool call opens one connection to the running launcher on `127.0.0.1`, sends the token and the call, and reads one reply. In the launcher the connection's own thread runs the tool step by step and hops to the UI thread with a blocking `ask()` whenever it needs `App`.

**Tech Stack:** Rust 2021, serde_json, std `TcpListener`, Slint, regex, `getrandom` 0.3 (already in `Cargo.lock`), `windows-sys`.

**Spec:** `docs/superpowers/specs/2026-12-25-mcp-support-design.md`

## Global Constraints

- No code comments anywhere, including tests and Slint. Match the existing style; no co-author or attribution trailer
- Commit locally per task as `[+] What changed - Area`. Push to `main` only after Task 8: every push publishes a release
- MCP is off by default. While off: no listener, no launcher start, error `Turn on MCP in CxLauncher under Settings`
- No async runtime and no MCP SDK. Only JSON-RPC lines go to stdout
- Protocol versions: `2026-07-28` (per-request `_meta`) and, after `initialize`, `2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`
- Never settable over MCP: `pre_launch`, `post_exit`, `wrapper`, `env`, `java`. Report only which are present
- `delete_profile` and `remove_mod` work only on profiles with `source == "mcp"`
- `cargo test` passes after every task. `cargo clippy --all-targets -- -D warnings` passes from Task 5 on; before that only `dead_code` may show

## Review Focus

- A call that timed out because a file dialog blocked the window must not run later, after the agent was told it failed (Task 3)
- A start that fails while preparing must not leave its one-run arguments, world or server for the user's next Play (Task 2)
- `install_mods` and `start_game` sent in parallel must not start a half-installed profile, and two parallel installs must not lose index entries (Task 4)
- `add_mod_file` with a new version under a new file name leaves two copies of one mod; the result must say so (Task 4)
- The agent closing must not hang because the launcher it started still holds its pipes (Task 6)

---

### Task 1: Numbered log lines

**Files:** Modify and test `src/app/console.rs`

**Interfaces, produces:**
```rust
pub struct Slice { pub session: u64, pub lines: Vec<(u64, Level, String)>, pub next: u64, pub missed: u64 }
impl Console {
    pub fn session(&self) -> u64;
    pub fn next(&self) -> u64;
    pub fn since(&self, from: u64, limit: usize, keep: impl Fn(Level, &str) -> bool) -> Slice;
}
```
Line numbers start at 0 in each session. `clear()` starts a new session. `next` is the number to read from next time: one past the last line examined. `missed` counts lines from `from` on that were already trimmed.

- [ ] **Step 1: Write the failing test** `numbers_lines_across_trimming_and_sessions`

```rust
let mut c = Console::default();
c.clear();
assert_eq!(c.session(), 1);
for i in 0..KEEP + 1 { c.push(Level::Info, i.to_string()); }
let s = c.since(0, 2, |_, _| true);
assert_eq!((s.missed, s.lines[0].0, s.lines[0].2.as_str(), s.next), (TRIM as u64, TRIM as u64, "4000", TRIM as u64 + 2));
assert_eq!(c.next(), KEEP as u64 + 1);
let last = c.since(0, 10, |_, t| t == "20000");
assert_eq!((last.lines.len(), last.next), (1, KEEP as u64 + 1));
c.clear();
assert_eq!((c.session(), c.next(), c.since(0, 10, |_, _| true).lines.len()), (2, 0, 0));
```

- [ ] **Step 2:** Run `cargo test console`. Expected: does not compile, `session` not found
- [ ] **Step 3:** Implement. Store `session` and `dropped: u64`; a line's number is `dropped + index`
- [ ] **Step 4:** Run `cargo test console`. Expected: PASS
- [ ] **Step 5:** Commit `[+] Numbered console lines per game session - Console`

### Task 2: One-run options and run facts

**Files:** Modify `src/app/play.rs`, `src/app/mod.rs`, `src/app/profiles.rs`

**Interfaces, produces:**
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ready { Log, Timer }
#[derive(Clone, Debug, Default)]
pub struct Once { pub jvm_args: String, pub server: String, pub world: String }
#[derive(Clone, Debug)]
pub struct Ended { pub profile: String, pub session: u64, pub code: i32, pub stopped: bool, pub seconds: u64 }
pub(super) fn ready_by(lines: &[(Level, String)], seconds: u64) -> Option<Ready>;
pub(super) fn launch_options(settings: &Settings, profile: &Profile, once: &Once) -> Options;
```
`Run::Playing.ready` becomes `Option<Ready>`. `App` gets `once: Once` (replaces `pending_world`) and `last: Option<Ended>`. `busy_with` becomes `pub(super)`.

- [ ] **Step 1: Write the failing tests** in `play.rs`

```rust
#[test]
fn tells_a_ready_line_from_the_timer() {
    let line = |t: &str| vec![(Level::Info, t.to_string())];
    assert_eq!(ready_by(&line("Sound engine started"), 3), Some(Ready::Log));
    assert_eq!(ready_by(&line("Loading"), 25), Some(Ready::Timer));
    assert_eq!(ready_by(&line("Loading"), 24), None);
}

#[test]
fn one_run_options_sit_on_top_of_the_profile() {
    let settings = Settings { jvm_args: "-Da=1".into(), memory: 4096, ..Default::default() };
    let profile = Profile { jvm_args: "-Db=2".into(), server: "home".into(), ..Default::default() };
    let once = Once { jvm_args: "-Dc=3".into(), server: "test".into(), world: "New World".into() };
    let o = launch_options(&settings, &profile, &once);
    assert_eq!(split_args(&o.jvm_args), ["-Da=1", "-Db=2", "-Dc=3"]);
    assert_eq!((o.server.as_str(), o.world.as_str(), o.memory), ("test", "New World", 4096));
    assert_eq!(launch_options(&settings, &profile, &Once::default()).server, "home");
}
```

- [ ] **Step 2:** Run `cargo test play`. Expected: does not compile
- [ ] **Step 3:** Implement. `prepared()` takes `once` with `std::mem::take` as its first statement, before any early return. `cancel` needs nothing extra because it ends in `prepared()`. `ended()` sets `last`
- [ ] **Step 4:** Run `cargo test`. Expected: PASS
- [ ] **Step 5:** Commit `[+] Kept one-run launch options and the last exit - Play`

### Task 3: Headless App and `ask`

**Files:** Modify `src/app/mod.rs`; create `src/app/agent.rs`

**Interfaces, produces:**
```rust
pub(super) fn ask<T: Send + 'static>(f: impl FnOnce(&mut App) -> T + Send + 'static) -> Result<T, String>;
impl App { fn build(ui: Weak<AppWindow>, core: Core, args: crate::cli::Args) -> App; }
#[cfg(test)] pub(crate) mod bench { pub struct Bench; impl Bench { pub fn new(core: Core) -> Bench; pub fn call(&self, tool: &str, args: Value) -> Result<Value, String>; pub fn with<T: Send + 'static>(&self, f: impl FnOnce(&mut App) -> T + Send + 'static) -> T; } }
```
`run()` uses `App::build`. In test builds `later` pushes to a process-wide queue instead of the Slint loop. `Bench` owns a thread that builds an `App` with `Weak::default()`, drains that queue and calls `tick()` every 20 ms while a game runs. It holds a global lock so benches run one at a time, and stops its thread on drop.

`ask` sends `f` through `later` and waits 10 seconds. A shared `AtomicBool` is claimed once, either by the closure before it runs or by the waiter when it gives up, so a late closure does nothing. Error: `CxLauncher is busy, close any open file dialog and try again`.

- [ ] **Step 1: Write the failing tests** in `agent.rs`

```rust
#[test]
fn asks_the_app_and_gets_an_answer() {
    let bench = Bench::new(core());
    assert_eq!(bench.with(|app| app.profiles.list.len()), 1);
}

#[test]
fn a_call_that_gave_up_never_runs_later() {
    let ran = Arc::new(AtomicBool::new(false));
    let seen = ran.clone();
    let (late, result) = ask_with(Duration::from_millis(20), move |_: &mut App| seen.store(true, Ordering::SeqCst));
    assert!(result.unwrap_err().contains("busy"));
    Bench::new(core()).with(move |app| late(app));
    assert!(!ran.load(Ordering::SeqCst));
}
```
`ask_with` is the test seam: it builds the guarded closure and hands it back instead of queueing it. `ask` shares the same guard function.

- [ ] **Step 2:** Run `cargo test agent`. Expected: does not compile
- [ ] **Step 3:** Implement as above. `core()` in tests uses a fresh temp dir and `Endpoints::local("http://127.0.0.1:9")`
- [ ] **Step 4:** Run `cargo test`. Expected: PASS
- [ ] **Step 5:** Commit `[+] Let background work ask the app and wait for an answer - Launcher`

### Task 4: The tools

**Files:** Create `src/mcp/mod.rs`, `src/mcp/tools.rs`; modify `src/app/agent.rs`, `src/app/mods.rs`, `src/app/profiles.rs`, `src/app/play.rs`, `src/main.rs`

**Interfaces, produces:**
```rust
pub fn list() -> Vec<Value>;
pub fn call(name: &str, args: &Value) -> Result<Value, String>;
pub(super) fn install_into(core: &Core, profile: &Profile, game: &str, projects: &[String], threads: usize) -> Result<Installed, String>;
impl App { pub(super) fn drop_profile(&mut self, id: &str) -> Result<Profile, String>; }
```
`install_into` loads the skip list from that profile's own index file, saves the index, and holds one process-wide lock for the whole install. `install_projects` calls it too. `drop_profile` is the part of `delete_profile` without toasts and without deleting the folder.

Arguments are parsed into structs with `deny_unknown_fields`, and every schema has `additionalProperties: false`. `profile` accepts an id or a name; an id wins, then a unique name ignoring case, otherwise an error that lists the ids.

| Tool | Arguments (`?` optional) | Result keys |
| --- | --- | --- |
| `launcher_status` | none | `state` (`idle`, `preparing`, `playing`), `profile`, `selected`, `session`, `pid`, `seconds`, `ready` (`no`, `log`, `timer`), `progress`, `stage`, `error`, `last_exit` |
| `list_profiles` | none | `profiles[]`: `id`, `name`, `minecraft`, `loader`, `made_by_agent` |
| `get_profile` | `profile` | the settings below, `folder`, `mods[]` (`file`, `id`, `name`, `version`, `enabled`), `user_commands[]` |
| `create_profile` | `name`, `minecraft?`, `loader?` (`fabric`, `quilt`, `forge`, `neoforge`, `vanilla`; default `vanilla`), `loader_version?`, `memory_mb?`, `jvm_args?`, `server?`, `cxvisuals?` | as `get_profile` |
| `update_profile` | `profile` and any of the above | as `get_profile` |
| `delete_profile` | `profile` | `deleted` |
| `list_minecraft_versions` | `snapshots?`, `query?` | `latest`, `versions[]`, at most 100 |
| `search_mods` | `query`, `minecraft?`, `loader?` | `mods[]`: `id`, `slug`, `title`, `description`, `downloads` |
| `install_mods` | `profile`, `mods[]` | `installed[]` file names, `unavailable[]` |
| `add_mod_file` | `profile`, `path` | `file`, `mod_id`, `also_installed[]` |
| `set_mod_enabled` | `profile`, `file`, `enabled` | `file` |
| `remove_mod` | `profile`, `file` | `removed` |
| `start_game` | `profile`, `jvm_args?`, `world?`, `server?` | `session` |
| `wait_for_game` | `session`, `until?` (`ready`, `exit`; default `ready`), `pattern?`, `since?`, `timeout_seconds?` (1 to 50, default 30) | `outcome` (`ready`, `matched`, `exited`, `failed`, `timeout`), `line`, `next`, `status` |
| `stop_game` | none | `was` |
| `read_log` | `since?`, `limit?` (1 to 1000, default 200), `level?` (`all`, `warn`, `error`), `contains?` | `session`, `lines[]` (`n`, `level`, `text`), `next`, `missed` |
| `diagnose` | none | `causes[]` (`title`, `advice`), `errors[]` last 40, `crash_report` (`file`, `text` cut to 20000 characters) |

Rules the table does not show:
- Unknown Minecraft versions are refused when the manifest is available. `cxvisuals: true` needs Fabric, and is refused when `client::supports` says `Some(false)`
- `create_profile` sets `source: "mcp"` and does not select the profile. `duplicate_profile` clears a `source` of `"mcp"`
- Changes to a profile with `busy_with(id)` are refused: `<name> is running, stop the game first`
- `App.jobs: HashSet<String>` holds profiles with an install in progress. `start_game` refuses them: `Mods are still being installed in <name>`
- `start_game` refuses when not idle, and when there is no account: `Sign in to CxLauncher first`. It returns `console.session() + 1`
- `wait_for_game`: idle with `console.session() < session` is `failed`, with the error in `status`. Exit always ends the wait. It polls every 200 ms. A bad `pattern` is an error
- `pattern` starts at `since`, or at line 0 of `session`
- `add_mod_file` needs an absolute path to an existing `.jar`. The same file name is overwritten. `also_installed` lists other enabled jars with the same mod id
- File names go through `bare_name`. `crash_report` is the newest file in `crash-reports` written since the last start
- All log text, crash reports and errors go through `share::redact(text, None)`, and the stored tokens of all accounts are replaced as well
- Each change shows a toast that starts with `Agent`, such as `Agent created Test 1.21`

- [ ] **Step 1: Write the failing tests** in `agent.rs`

```rust
#[test]
fn only_touches_what_an_agent_made() {
    let bench = Bench::new(core());
    let made = bench.call("create_profile", json!({"name": "T", "loader": "fabric"})).unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    assert_eq!(made["made_by_agent"], true);
    assert!(bench.call("delete_profile", json!({"profile": "minecraft"})).unwrap_err().contains("not made by an agent"));
    assert_eq!(bench.call("delete_profile", json!({"profile": id})).unwrap()["deleted"], "T");
}

#[test]
fn refuses_fields_that_run_programs() {
    let bench = Bench::new(core());
    for key in ["pre_launch", "post_exit", "wrapper", "env", "java"] {
        assert!(bench.call("update_profile", json!({"profile": "minecraft", key: "x"})).unwrap_err().contains(key));
    }
}

#[test]
fn names_user_commands_without_showing_them() {
    let bench = Bench::new(core());
    bench.with(|app| app.profiles.list[0].env = "KEY=hidden".into());
    let p = bench.call("get_profile", json!({"profile": "Minecraft"})).unwrap();
    assert_eq!(p["user_commands"], json!(["environment variables"]));
    assert!(!p.to_string().contains("hidden"));
}

#[test]
fn copies_a_local_jar_and_reports_a_second_copy() {
    let bench = Bench::new(core());
    let (one, two) = (mod_jar("a-1.0.jar", "a"), mod_jar("a-1.1.jar", "a"));
    bench.call("add_mod_file", json!({"profile": "minecraft", "path": one})).unwrap();
    let r = bench.call("add_mod_file", json!({"profile": "minecraft", "path": two})).unwrap();
    assert_eq!((&r["mod_id"], &r["also_installed"]), (&json!("a"), &json!(["a-1.0.jar"])));
    assert!(bench.call("add_mod_file", json!({"profile": "minecraft", "path": "a.jar"})).is_err());
    assert!(bench.call("set_mod_enabled", json!({"profile": "minecraft", "file": "../x.jar", "enabled": false})).is_err());
}

#[test]
fn will_not_start_without_an_account_or_during_an_install() {
    let bench = Bench::new(core());
    assert_eq!(bench.call("start_game", json!({"profile": "minecraft"})).unwrap_err(), "Sign in to CxLauncher first");
    bench.with(|app| { app.accounts.list.push(offline("Tester")); app.jobs.insert("minecraft".into()); });
    assert!(bench.call("start_game", json!({"profile": "minecraft"})).unwrap_err().contains("still being installed"));
}

#[test]
fn hides_tokens_in_the_log() {
    let bench = Bench::new(core());
    bench.with(|app| {
        app.accounts.list.push(Account { token: "very-secret-token".into(), ..offline("Tester") });
        app.console.push(Level::Error, "oops very-secret-token".into());
    });
    let log = bench.call("read_log", json!({"level": "error"})).unwrap();
    assert_eq!(log["lines"][0]["text"], "oops <hidden>");
}
```
In `tools.rs`, `every_tool_has_a_closed_schema`: 17 unique names, each with a description and an `inputSchema` with `type: object` and `additionalProperties: false`. In `agent.rs`, `every_listed_tool_is_known`: no listed name returns `Unknown tool`.

- [ ] **Step 2:** Run `cargo test agent`, then `cargo test tools`. Expected: does not compile
- [ ] **Step 3:** Implement the tools as the table and rules say
- [ ] **Step 4:** Run `cargo test`. Expected: PASS
- [ ] **Step 5: Write the end to end test** `an_agent_starts_a_game_and_reads_its_log` in the `launch` module of `src/e2e.rs`, using `serve_world`: a 26.2 Fabric profile, two parallel `install_mods` calls whose entries both end up in the index, `start_game` with `jvm_args: "-Dfabric.addMods=agent"`, `wait_for_game` with `pattern: "FakeKnot started"` gives `matched`, `until: "exit"` gives `exited` with code 0, `read_log` with `contains: "addMods=agent"` finds one line, and `app.once` is empty afterwards. A second start with the mock routes cleared and an unknown loader version gives `failed` and also leaves `app.once` empty
- [ ] **Step 6:** Run it in WSL Ubuntu with `cargo test --target-dir /tmp/cxl-target launch` if Rust and a JDK are there; otherwise CI is the first run, and the final report says so
- [ ] **Step 7:** Commit `[+] Added tools for agents to manage profiles, mods and the game - MCP`

### Task 5: Local link and the setting

**Files:** Create `src/mcp/link.rs`; modify `src/paths.rs`, `src/store.rs`, `src/app/settings.rs`, `src/app/mod.rs`, `Cargo.toml`

**Interfaces, produces:**
```rust
#[derive(Serialize, Deserialize, Default)] pub struct Address { pub port: u16, pub token: String }
pub struct Server;
impl Server { pub fn start(paths: &Paths, handler: fn(&str, &Value) -> Result<Value, String>) -> Server; pub fn stop(&self); }
pub enum Failure { Unreachable, Tool(String) }
pub fn call(paths: &Paths, name: &str, args: &Value) -> Result<Value, Failure>;
```
`Paths::link()` is `mcp.json`. `Settings.mcp: bool` defaults to false. Setting key `"mcp"` starts or stops the server, startup starts it when on, `shutdown` stops it.

One line in, one line out per connection: `{"token", "tool", "arguments"}` then `{"ok": value}` or `{"error": text}`. The token is 32 bytes from `getrandom` as hex, compared without an early exit. Lines over 1 MiB, or no line within 5 seconds, close the connection. The tool name `ping` is answered by the link itself. `start` first pings the address in the file; while another launcher answers, it retries every 5 seconds instead of taking over. `stop` closes the listener and open connections, and removes the file only if it holds its own token.

- [ ] **Step 1: Write the failing tests** `answers_only_with_the_token` (right token gives the handler's value, wrong token gives a closed connection and the handler is not called), `ignores_a_stale_address` (file with a dead port: `call` is `Unreachable`, `start` replaces it), `first_launcher_keeps_the_link` (second `start` leaves the file unchanged), `stop_removes_only_its_own_file`
- [ ] **Step 2:** Run `cargo test link`. Expected: does not compile
- [ ] **Step 3:** Implement, add `getrandom = "0.3"`, and pass `app::agent::call` as the handler
- [ ] **Step 4:** Run `cargo test` and `cargo clippy --all-targets -- -D warnings`. Expected: both pass
- [ ] **Step 5:** Commit `[+] Added the private local link agents connect through - MCP`

### Task 6: The relay

**Files:** Create `src/mcp/relay.rs`; modify `src/main.rs`, `src/cli.rs`, `src/shortcut.rs`, `Cargo.toml`

**Interfaces, produces:**
```rust
pub fn run() -> i32;
fn answer(line: &str, call: &dyn Fn(&str, &Value) -> Result<Value, String>) -> Option<Value>;
pub fn launcher_path() -> Result<PathBuf, String>;   // shortcut.rs: APPIMAGE, then current_exe
```
`cli::Args` gets `mcp: bool`. `main` runs the relay before `app::run()`.

Protocol:
- `server/discover`: `supportedVersions: ["2026-07-28"]`, `capabilities: {"tools": {}}`, `instructions`, `ttlMs: 3600000`, `cacheScope: "public"`
- `initialize`: echoes a known older version, otherwise answers `2025-11-25`; `serverInfo` name `cxlauncher`
- `ping` gives `{}`. `tools/list` gives all tools, with the same two cache fields. Requests without `id` get no answer
- Every result has `resultType: "complete"` and `_meta["io.modelcontextprotocol/serverInfo"]`
- A `_meta` protocol version other than `2026-07-28` gives error `-32022` with `data.supported` and `data.requested`. Bad JSON `-32700`, not a request `-32600`, unknown method `-32601`, unknown tool or missing name `-32602`
- A tool error is a normal result with `isError: true`. Values are sent as one compact JSON text item

Each `tools/call` runs in its own thread; stdout is behind one lock. `notifications/cancelled` drops the reply for that id. End of stdin exits at once.

Starting the launcher: if `settings.json` has `mcp` off, return the Settings error. On `Unreachable`, one thread at a time starts `launcher_path()` with null stdio and polls every 250 ms for 30 seconds. On Windows the relay first clears the inherit flag on its three standard handles, and uses `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`, retrying without the last flag if that fails. On Linux it uses `process_group(0)`.

- [ ] **Step 1: Write the failing tests** `speaks_the_current_protocol`, `speaks_the_older_handshake`, `reports_protocol_errors` (one assert per code above), `tool_failures_are_results`, `notifications_get_no_answer`, all through `answer`, and `cli::tests::reads_mcp`
- [ ] **Step 2:** Run `cargo test relay`. Expected: does not compile
- [ ] **Step 3:** Implement
- [ ] **Step 4:** Run `cargo test` and clippy. Expected: both pass
- [ ] **Step 5:** Commit `[+] Added cxlauncher --mcp for Claude Code and other agents - MCP`

### Task 7: Settings, updates and README

**Files:** Modify `ui/types.slint`, `ui/settings.slint`, `src/app/settings.rs`, `src/app/mod.rs`, `src/app/updater.rs`, `src/mcp/relay.rs`, `src/mcp/link.rs`, `README.md`

- [ ] **Step 1:** Add `mcp: bool` to `SettingsView` and an `AI agents` group before `Privacy`, with this copy: `Allow AI agents (MCP)` / `Agents on this PC can create profiles, add mods, start the game and read its log. Mods and Java arguments they add run with your permissions.`; `Set up Claude Code` / `Copies the command that adds CxLauncher.`; `Other agents` / `Copies the JSON entry most MCP apps use.` The last two rows show only while it is on
- [ ] **Step 2: Write the failing test** `setup_text_quotes_the_path` for `pub fn setup_command(exe: &Path) -> String` and `pub fn setup_json(exe: &Path) -> String` in `relay.rs`: the first is `claude mcp add --scope user cxlauncher -- "C:\My Apps\cxlauncher.exe" --mcp`, the second parses to `{"mcpServers": {"cxlauncher": {"command": <path>, "args": ["--mcp"]}}}`
- [ ] **Step 3:** Implement both, and the commands `mcp-copy-claude` and `mcp-copy-json` through `App::copy`
- [ ] **Step 4: Write the failing test** `an_update_asks_relays_to_leave` in `link.rs`: `pub fn retire(paths: &Paths)` writes `mcp-stop`, and `pub fn retired(paths: &Paths, since: SystemTime) -> bool` is true only for a file newer than `since`
- [ ] **Step 5:** Implement. The relay checks every 500 ms and exits. On Windows `update_installed` calls `retire` and waits 1 second off the UI thread before it starts the installer, so the running exe is not locked
- [ ] **Step 6:** README: a `Use it with AI agents` section (turn it on, both setups, tool table, limits), `--mcp` under `Command line`, the privacy note from the spec, `mcp.json` under `Files`, and `mcp/` under `Layout`
- [ ] **Step 7:** Run `cargo test` and clippy, then commit `[+] Added the AI agents setting, setup buttons and docs - Settings`

### Task 8: Real run and release

- [ ] **Step 1:** `cargo build --release`. Use a scratch `CXLAUNCHER_HOME` with `mcp` on and an offline account, so the user's profiles stay untouched
- [ ] **Step 2:** Drive `target/release/cxlauncher.exe --mcp` over pipes from a script. With the launcher closed: `tools/list` opens no window, `launcher_status` opens one, and closing stdin ends the relay within 2 seconds while the launcher stays open
- [ ] **Step 3:** Through the tools: create a real 1.21.11 Fabric profile, install `sodium`, start, wait for ready, read the log, stop. Then add a jar that needs a missing mod, start again, and check that `diagnose` names the cause
- [ ] **Step 4:** Turn MCP off in Settings. Expected: the next call returns the Settings error and `mcp.json` is gone
- [ ] **Step 5:** Look at a screenshot of the Settings group in light and dark
- [ ] **Step 6:** Remove the scratch home, run `cargo test` and clippy once more, commit the spec and plan, push `main`, and watch CI until the release is published
