use super::{link, tools};
use crate::paths::{load_json, Paths};
use crate::store::Settings;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_KEY: &str = "io.modelcontextprotocol/serverInfo";
const START_WAIT: Duration = Duration::from_secs(30);
const INSTRUCTIONS: &str = "Controls CxLauncher, a Minecraft launcher on this PC. To test a mod: create_profile with a loader, add_mod_file or install_mods, start_game, wait_for_game, then read_log or diagnose.";

type Call<'a> = &'a dyn Fn(&str, &Value) -> Result<Value, String>;

fn server_info() -> Value {
    json!({"name": "cxlauncher", "title": "CxLauncher", "version": env!("CARGO_PKG_VERSION")})
}

fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn success(id: &Value, mut result: Value) -> Value {
    result["resultType"] = "complete".into();
    result["_meta"] = json!({SERVER_KEY: server_info()});
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn check_version(id: &Value, method: &str, meta: &Value) -> Result<(), Value> {
    let Some(version) = meta.get(VERSION_KEY) else {
        return if method == "server/discover" { Err(failure(id, -32602, "The request names no protocol version")) } else { Ok(()) };
    };
    if version != MODERN {
        let mut error = failure(id, -32022, "Unsupported protocol version");
        error["error"]["data"] = json!({"supported": [MODERN], "requested": version});
        return Err(error);
    }
    if !meta.get(CAPABILITIES_KEY).is_some_and(Value::is_object) {
        return Err(failure(id, -32602, "The request names no client capabilities"));
    }
    Ok(())
}

fn respond(message: &Value, call: Call) -> Option<Value> {
    let id = message.get("id");
    let method = message.get("method").and_then(Value::as_str);
    let valid_id = id.is_none_or(|i| i.is_string() || i.is_number());
    let (Some(method), true, true) = (method, valid_id, message["jsonrpc"] == "2.0") else {
        return Some(failure(id.filter(|_| valid_id).unwrap_or(&Value::Null), -32600, "Invalid request"));
    };
    let id = id?;
    let params = &message["params"];
    if let Err(error) = check_version(id, method, &params["_meta"]) {
        return Some(error);
    }
    let result = match method {
        "server/discover" => json!({
            "supportedVersions": [MODERN],
            "capabilities": {"tools": {}},
            "instructions": INSTRUCTIONS,
            "ttlMs": 3_600_000,
            "cacheScope": "public"
        }),
        "initialize" => {
            let wanted = params["protocolVersion"].as_str().unwrap_or_default();
            let version = LEGACY.into_iter().find(|v| *v == wanted).unwrap_or(LEGACY[0]);
            json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": server_info(), "instructions": INSTRUCTIONS})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools::list(), "ttlMs": 3_600_000, "cacheScope": "public"}),
        "tools/call" => {
            let Some(name) = params["name"].as_str().filter(|n| tools::known(n)) else {
                return Some(failure(id, -32602, "Unknown tool"));
            };
            let (text, failed) = match call(name, &params["arguments"]) {
                Ok(value) => (value.to_string(), false),
                Err(e) => (e, true),
            };
            json!({"content": [{"type": "text", "text": text}], "isError": failed})
        }
        _ => return Some(failure(id, -32601, "Method not found")),
    };
    Some(success(id, result))
}

fn parse(line: &str) -> Result<Value, Value> {
    serde_json::from_str(line).map_err(|_| failure(&Value::Null, -32700, "Parse error"))
}

#[cfg(test)]
fn answer(line: &str, call: Call) -> Option<Value> {
    match parse(line) {
        Ok(message) => respond(&message, call),
        Err(error) => Some(error),
    }
}

fn write(message: &Value) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{message}").and_then(|_| out.flush()).is_err() {
        std::process::exit(0);
    }
}

#[cfg(windows)]
fn keep_pipes_private() {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for kind in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            SetHandleInformation(GetStdHandle(kind), HANDLE_FLAG_INHERIT, 0);
        }
    }
}

#[cfg(not(windows))]
fn keep_pipes_private() {}

fn launcher(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    cmd
}

#[cfg(windows)]
fn open_launcher(exe: &Path) -> std::io::Result<Child> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
    let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    launcher(exe).creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB).spawn().or_else(|_| launcher(exe).creation_flags(flags).spawn())
}

#[cfg(not(windows))]
fn open_launcher(exe: &Path) -> std::io::Result<Child> {
    use std::os::unix::process::CommandExt;
    launcher(exe).process_group(0).spawn()
}

fn ensure_launcher(paths: &Paths) -> Result<(), String> {
    static OPENED: Mutex<Option<Child>> = Mutex::new(None);
    let mut opened = OPENED.lock().unwrap_or_else(PoisonError::into_inner);
    if link::alive(paths) {
        return Ok(());
    }
    if !opened.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None))) {
        let exe = crate::shortcut::launcher_path()?;
        *opened = Some(open_launcher(&exe).map_err(|e| format!("Could not open CxLauncher: {e}"))?);
    }
    let started = Instant::now();
    while started.elapsed() < START_WAIT {
        std::thread::sleep(Duration::from_millis(250));
        if link::alive(paths) {
            return Ok(());
        }
    }
    Err("CxLauncher did not answer within 30 seconds".into())
}

fn deliver(paths: &Paths, tool: &str, arguments: &Value) -> Result<Value, String> {
    if !load_json::<Settings>(&paths.settings()).mcp {
        return Err("Turn on MCP in CxLauncher under Settings".into());
    }
    if !link::alive(paths) {
        ensure_launcher(paths)?;
    }
    link::call(paths, tool, arguments)
}

fn leave_when_retired(paths: Paths) {
    let since = SystemTime::now();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(500));
        if link::retired(&paths, since) {
            std::process::exit(0);
        }
    });
}

pub fn run() -> i32 {
    keep_pipes_private();
    let paths = Paths::new(Paths::default_root());
    leave_when_retired(paths.clone());
    let active: Arc<Mutex<HashSet<String>>> = Arc::default();
    let mut input = std::io::stdin().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(input.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            return 0;
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim().is_empty() {
            continue;
        }
        let message = match parse(&text) {
            Ok(message) => message,
            Err(error) => {
                write(&error);
                continue;
            }
        };
        let method = message["method"].as_str().unwrap_or_default();
        if method == "notifications/cancelled" {
            active.lock().unwrap().remove(&message["params"]["requestId"].to_string());
        } else if method == "tools/call" {
            let (paths, active) = (paths.clone(), active.clone());
            let id = message["id"].to_string();
            active.lock().unwrap().insert(id.clone());
            std::thread::spawn(move || {
                let reply = respond(&message, &|tool, arguments| deliver(&paths, tool, arguments));
                if active.lock().unwrap().remove(&id) {
                    if let Some(reply) = reply {
                        write(&reply);
                    }
                }
            });
        } else if let Some(reply) = respond(&message, &|_, _| Err("not a tool call".into())) {
            write(&reply);
        }
    }
}

pub fn setup_command(exe: &Path) -> String {
    format!("claude mcp add --scope user cxlauncher \"--\" \"{}\" --mcp", exe.display())
}

pub fn setup_json(exe: &Path) -> String {
    serde_json::to_string_pretty(&json!({"mcpServers": {"cxlauncher": {"command": exe.to_string_lossy(), "args": ["--mcp"]}}})).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(message: Value) -> Option<Value> {
        answer(&message.to_string(), &|tool, arguments| if tool == "stop_game" { Err("nope".into()) } else { Ok(json!({"tool": tool, "got": arguments})) })
    }

    fn modern(method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({VERSION_KEY: MODERN, CAPABILITIES_KEY: {}});
        json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})
    }

    fn code(message: Value) -> i64 {
        ask(message).unwrap()["error"]["code"].as_i64().unwrap()
    }

    #[test]
    fn speaks_the_current_protocol() {
        let found = ask(modern("server/discover", json!({}))).unwrap();
        assert_eq!(found["id"], 7);
        assert_eq!(found["result"]["supportedVersions"], json!([MODERN]));
        assert_eq!(found["result"]["resultType"], "complete");
        assert_eq!(found["result"]["_meta"][SERVER_KEY]["name"], "cxlauncher");
        assert_eq!(ask(modern("tools/list", json!({}))).unwrap()["result"]["tools"].as_array().unwrap().len(), 17);
        let called = ask(modern("tools/call", json!({"name": "read_log", "arguments": {"limit": 5}}))).unwrap();
        assert_eq!(called["result"]["isError"], false);
        let text: Value = serde_json::from_str(called["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, json!({"tool": "read_log", "got": {"limit": 5}}));
    }

    #[test]
    fn speaks_the_older_handshake() {
        let open = |v: &str| ask(json!({"jsonrpc": "2.0", "id": "a", "method": "initialize", "params": {"protocolVersion": v}})).unwrap()["result"]["protocolVersion"].clone();
        assert_eq!(open("2025-06-18"), "2025-06-18");
        assert_eq!(open("1999-01-01"), "2025-11-25");
        assert!(ask(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap()["result"]["tools"].is_array());
        assert!(ask(json!({"jsonrpc": "2.0", "id": 3, "method": "ping"})).unwrap().get("error").is_none());
    }

    #[test]
    fn reports_protocol_errors() {
        let mut old = modern("tools/list", json!({}));
        old["params"]["_meta"][VERSION_KEY] = "1900-01-01".into();
        let refused = ask(old).unwrap();
        assert_eq!(refused["error"]["code"], -32022);
        assert_eq!(refused["error"]["data"], json!({"supported": [MODERN], "requested": "1900-01-01"}));
        assert_eq!(answer("{", &|_, _| Ok(Value::Null)).unwrap()["error"]["code"], -32700);
        assert_eq!(code(json!([])), -32600);
        assert_eq!(code(json!({"jsonrpc": "2.0", "id": 1})), -32600);
        assert_eq!(code(modern("nope", json!({}))), -32601);
        assert_eq!(code(modern("tools/call", json!({"name": "nope"}))), -32602);
        assert_eq!(code(modern("tools/call", json!({}))), -32602);
        assert_eq!(code(json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover"})), -32602);
        assert_eq!(code(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": {VERSION_KEY: MODERN}}})), -32602);
    }

    #[test]
    fn tool_failures_are_results() {
        let r = ask(modern("tools/call", json!({"name": "stop_game"}))).unwrap();
        assert_eq!((&r["result"]["isError"], &r["result"]["content"][0]["text"]), (&json!(true), &json!("nope")));
    }

    #[test]
    fn notifications_get_no_answer() {
        assert_eq!(ask(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})), None);
    }

    #[test]
    fn setup_text_quotes_the_path() {
        let exe = Path::new("C:\\My Apps\\cxlauncher.exe");
        assert_eq!(setup_command(exe), "claude mcp add --scope user cxlauncher \"--\" \"C:\\My Apps\\cxlauncher.exe\" --mcp");
        let parsed: Value = serde_json::from_str(&setup_json(exe)).unwrap();
        assert_eq!(parsed, json!({"mcpServers": {"cxlauncher": {"command": "C:\\My Apps\\cxlauncher.exe", "args": ["--mcp"]}}}));
    }
}
