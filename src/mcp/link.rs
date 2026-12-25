use crate::download::hex;
use crate::paths::{load_json, write_atomic, write_private, Paths};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

const LINE_LIMIT: u64 = 1 << 20;
const FIRST_LINE_WAIT: Duration = Duration::from_secs(5);
const PING_WAIT: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_secs(5);

pub type Handler = fn(&str, &Value) -> Result<Value, String>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Address {
    pub port: u16,
    pub token: String,
}

#[derive(Deserialize)]
struct Request {
    token: String,
    tool: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Default)]
struct State {
    stopped: bool,
    address: Option<Address>,
    open: HashMap<u64, TcpStream>,
    count: u64,
}

type Shared = Arc<Mutex<State>>;

fn lock(state: &Shared) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

fn new_token() -> Option<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    Some(hex(&bytes))
}

pub struct Server {
    paths: Paths,
    state: Shared,
    wake: Sender<()>,
}

impl Server {
    pub fn start(paths: &Paths, handler: Handler) -> Server {
        let state = Shared::default();
        let (wake, woken) = mpsc::channel();
        let (shared, home) = (state.clone(), paths.clone());
        std::thread::spawn(move || loop {
            if !alive(&home) {
                if let Some(listener) = open(&home, &shared) {
                    return serve(listener, shared, handler);
                }
            }
            if woken.recv_timeout(RETRY) != Err(RecvTimeoutError::Timeout) {
                return;
            }
        });
        Server { paths: paths.clone(), state, wake }
    }

    pub fn stop(&self) {
        let _ = self.wake.send(());
        let mut state = lock(&self.state);
        state.stopped = true;
        for stream in state.open.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(address) = state.address.take() {
            if load_json::<Address>(&self.paths.link()) == address {
                let _ = std::fs::remove_file(self.paths.link());
            }
            let _ = TcpStream::connect_timeout(&local(address.port), PING_WAIT);
        }
    }
}

fn open(paths: &Paths, state: &Shared) -> Option<TcpListener> {
    let mut state = lock(state);
    if state.stopped {
        return None;
    }
    let listener = TcpListener::bind(local(0)).ok()?;
    let address = Address { port: listener.local_addr().ok()?.port(), token: new_token()? };
    write_private(&paths.link(), &serde_json::to_vec(&address).ok()?).ok()?;
    state.address = Some(address);
    Some(listener)
}

fn serve(listener: TcpListener, state: Shared, handler: Handler) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let (id, token) = {
            let mut s = lock(&state);
            let Some(token) = s.address.as_ref().map(|a| a.token.clone()).filter(|_| !s.stopped) else { return };
            let Ok(copy) = stream.try_clone() else { continue };
            s.count += 1;
            let id = s.count;
            s.open.insert(id, copy);
            (id, token)
        };
        let state = state.clone();
        std::thread::spawn(move || {
            let _ = reply(&stream, &token, handler);
            let _ = stream.shutdown(Shutdown::Both);
            lock(&state).open.remove(&id);
        });
    }
}

fn reply(mut stream: &TcpStream, token: &str, handler: Handler) -> std::io::Result<()> {
    stream.set_read_timeout(Some(FIRST_LINE_WAIT))?;
    let mut line = String::new();
    BufReader::new(stream.take(LINE_LIMIT)).read_line(&mut line)?;
    let Ok(request) = serde_json::from_str::<Request>(&line) else { return Ok(()) };
    if !same(&request.token, token) {
        return Ok(());
    }
    let answer = match request.tool.as_str() {
        "ping" => json!({"ok": "cxlauncher"}),
        tool => match handler(tool, &request.arguments) {
            Ok(value) => json!({"ok": value}),
            Err(e) => json!({"error": e}),
        },
    };
    stream.write_all(format!("{answer}\n").as_bytes())
}

fn send(address: &Address, tool: &str, arguments: &Value, wait: Option<Duration>) -> std::io::Result<Value> {
    let mut stream = TcpStream::connect_timeout(&local(address.port), PING_WAIT)?;
    stream.set_read_timeout(wait)?;
    stream.write_all(format!("{}\n", json!({"token": address.token, "tool": tool, "arguments": arguments})).as_bytes())?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

pub fn alive(paths: &Paths) -> bool {
    let address: Address = load_json(&paths.link());
    address.port != 0 && send(&address, "ping", &Value::Null, Some(PING_WAIT)).is_ok_and(|r| r["ok"] == "cxlauncher")
}

pub fn call(paths: &Paths, tool: &str, arguments: &Value) -> Result<Value, String> {
    let mut reply = send(&load_json(&paths.link()), tool, arguments, None).map_err(|_| "CxLauncher closed before it answered")?;
    match reply.get("error").and_then(Value::as_str) {
        Some(e) => Err(e.to_string()),
        None => Ok(reply["ok"].take()),
    }
}

pub fn retire(paths: &Paths) {
    let _ = write_atomic(&paths.link_stop(), b"");
}

pub fn retired(paths: &Paths, since: SystemTime) -> bool {
    std::fs::metadata(paths.link_stop()).and_then(|m| m.modified()).is_ok_and(|t| t > since)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn home() -> Paths {
        Paths::new(std::env::temp_dir().join(format!("cxl-link-{}", fastrand::u64(..))))
    }

    fn echo(tool: &str, arguments: &Value) -> Result<Value, String> {
        if tool == "fail" { Err("no".into()) } else { Ok(arguments.clone()) }
    }

    fn until(what: impl Fn() -> bool) {
        let started = Instant::now();
        while !what() {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn answers_only_with_the_token() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn counted(tool: &str, arguments: &Value) -> Result<Value, String> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            echo(tool, arguments)
        }
        let paths = home();
        let server = Server::start(&paths, counted);
        until(|| alive(&paths));
        assert_eq!(call(&paths, "echo", &json!({"a": 1})), Ok(json!({"a": 1})));
        assert_eq!(call(&paths, "fail", &Value::Null), Err("no".into()));
        let address: Address = load_json(&paths.link());
        assert!(send(&Address { token: "0".repeat(64), ..address }, "echo", &Value::Null, Some(PING_WAIT)).is_err());
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
        server.stop();
        assert!(!paths.link().exists() && !alive(&paths));
        let _ = std::fs::remove_dir_all(paths.root);
    }

    #[test]
    fn ignores_a_stale_address() {
        let paths = home();
        let dead = TcpListener::bind(local(0)).unwrap().local_addr().unwrap().port();
        write_private(&paths.link(), &serde_json::to_vec(&Address { port: dead, token: "old".into() }).unwrap()).unwrap();
        assert!(!alive(&paths));
        let server = Server::start(&paths, echo);
        until(|| alive(&paths));
        server.stop();
        let _ = std::fs::remove_dir_all(paths.root);
    }

    #[test]
    fn first_launcher_keeps_the_link() {
        let paths = home();
        let first = Server::start(&paths, echo);
        until(|| alive(&paths));
        let address: Address = load_json(&paths.link());
        let second = Server::start(&paths, echo);
        std::thread::sleep(Duration::from_millis(300));
        second.stop();
        assert_eq!(load_json::<Address>(&paths.link()), address);
        assert!(alive(&paths));
        first.stop();
        let _ = std::fs::remove_dir_all(paths.root);
    }

    #[test]
    fn stop_removes_only_its_own_file() {
        let paths = home();
        let server = Server::start(&paths, echo);
        until(|| alive(&paths));
        let other = serde_json::to_vec(&Address { port: 1, token: "other".into() }).unwrap();
        write_private(&paths.link(), &other).unwrap();
        server.stop();
        assert_eq!(std::fs::read(paths.link()).unwrap(), other);
        let _ = std::fs::remove_dir_all(paths.root);
    }

    #[test]
    fn an_update_asks_relays_to_leave() {
        let paths = home();
        assert!(!retired(&paths, SystemTime::UNIX_EPOCH));
        retire(&paths);
        assert!(retired(&paths, SystemTime::UNIX_EPOCH));
        assert!(!retired(&paths, SystemTime::now() + Duration::from_secs(60)));
        let _ = std::fs::remove_dir_all(paths.root);
    }
}
