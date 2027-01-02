//! A minimal in-process RESP2 server — the exact command surface the
//! deployment's Redis faces use and nothing else:
//!
//! * the string family (`GET`/`SET`+`EX`/`SETEX`/`DEL`/`EXISTS`/`TTL`/
//!   `EXPIRE`/`MGET`/`INCR`), the key walk (`SCAN`+`MATCH`/`KEYS`),
//!   and the connection handshake (`PING`/`AUTH`/`SELECT`/`CLIENT
//!   SETINFO` answered `+OK`),
//! * exactly TWO Lua scripts, recognized by their source text (a test
//!   fake does not interpret Lua): the token store's
//!   verify-and-revoke rotation and the login limiter's
//!   incr-if-not-locked counter. `EVALSHA` always answers NOSCRIPT so
//!   the client falls back to `EVAL` with the source in hand.
//!
//! Expiry is lazy: a read past the row's deadline deletes it. The
//! server binds `127.0.0.1:0`; a test drives it through
//! [`FakeRedis::url`] with the ordinary `redis` crate client.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One stored key: the value and its lazy deadline.
struct Entry {
    value: String,
    expires_at: Option<Instant>,
}

impl Entry {
    fn alive(&self) -> bool {
        // Option::is_none_or needs 1.82; the workspace MSRV is 1.81.
        self.expires_at
            .map_or(true, |deadline| Instant::now() < deadline)
    }
}

#[derive(Default)]
struct Store {
    map: HashMap<String, Entry>,
    /// SCRIPT LOAD's registry: hash → source (the client re-runs
    /// EVALSHA with the hash it computed; the answer must match).
    scripts: HashMap<String, String>,
}

impl Store {
    fn get(&mut self, key: &str) -> Option<&Entry> {
        let expired = self.map.get(key).map(|e| !e.alive()).unwrap_or(false);
        if expired {
            self.map.remove(key);
        }
        self.map.get(key)
    }

    fn set(&mut self, key: String, value: String, ttl: Option<u64>) {
        let expires_at = ttl.map(|s| Instant::now() + Duration::from_secs(s.max(1)));
        self.map.insert(key, Entry { value, expires_at });
    }

    fn ttl_secs(&self, key: &str) -> i64 {
        match self.map.get(key) {
            None => -2,
            Some(e) if !e.alive() => -2,
            Some(e) => match e.expires_at {
                None => -1,
                Some(deadline) => {
                    let ms = deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis();
                    ((ms + 500) / 1000) as i64
                }
            },
        }
    }

    /// The keys matching a `prefix*` style pattern (the deployments
    /// only ever walk with a trailing star).
    fn matching(&self, pattern: &str) -> Vec<String> {
        let (prefix, exact) = match pattern.strip_suffix('*') {
            Some(prefix) => (prefix, false),
            None => (pattern, true),
        };
        let mut keys: Vec<String> = self
            .map
            .iter()
            .filter(|(k, e)| {
                e.alive()
                    && (if exact {
                        k.as_str() == pattern
                    } else {
                        k.starts_with(prefix)
                    })
            })
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort();
        keys
    }
}

/// A running fake server: the shared store, its listener, and the
/// accept loop's handle (dropping the handle keeps the server running
/// until the test's runtime shuts down — the connection tasks die with
/// the runtime).
pub struct FakeRedis {
    url: String,
    store: Arc<Mutex<Store>>,
}

impl FakeRedis {
    /// Starts the server on an ephemeral port (needs a tokio runtime).
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().unwrap();
        let store = Arc::new(Mutex::new(Store::default()));
        let loop_store = Arc::clone(&store);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let store = Arc::clone(&loop_store);
                tokio::spawn(async move { serve(stream, store).await });
            }
        });
        Self {
            url: format!("redis://{addr}/"),
            store,
        }
    }

    /// The DSN a `redis::Client` dials.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// A connected manager over the fake.
    pub async fn manager(&self) -> redis::aio::ConnectionManager {
        let client = redis::Client::open(self.url.as_str()).expect("a well-formed DSN");
        client
            .get_connection_manager()
            .await
            .expect("the fake must accept the handshake")
    }

    /// Direct store read (the assertions that bypass the wire).
    pub fn get(&self, key: &str) -> Option<String> {
        self.store.lock().unwrap().get(key).map(|e| e.value.clone())
    }

    /// Whether a live (non-expired) row exists.
    pub fn exists(&self, key: &str) -> bool {
        self.store.lock().unwrap().get(key).is_some()
    }

    /// The stored row's TTL in seconds (-2 absent, -1 persistent).
    pub fn ttl(&self, key: &str) -> i64 {
        self.store.lock().unwrap().ttl_secs(key)
    }

    /// Drops every key.
    pub fn clear(&self) {
        self.store.lock().unwrap().map.clear();
    }
}

/// One connection's command loop: parse RESP2 arrays, answer, repeat.
async fn serve(mut stream: TcpStream, store: Arc<Mutex<Store>>) {
    let mut buf = Vec::with_capacity(4096);
    loop {
        let command = match read_command(&mut stream, &mut buf).await {
            Ok(Some(c)) => c,
            Ok(None) | Err(_) => break,
        };
        let mut reply = Vec::with_capacity(64);
        execute(&command, &store, &mut reply);
        if stream.write_all(&reply).await.is_err() {
            break;
        }
    }
}

/// Parses one RESP2 array command out of `buf`, reading more bytes as
/// needed. `Ok(None)` is a clean EOF.
async fn read_command(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<Vec<String>>> {
    loop {
        if let Some((command, consumed)) = try_parse(buf) {
            buf.drain(..consumed);
            return Ok(Some(command));
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Attempts to parse a `*N` array of bulk strings off the front of
/// `buf`; `None` when more bytes are needed.
fn try_parse(buf: &[u8]) -> Option<(Vec<String>, usize)> {
    if buf.first() != Some(&b'*') {
        // Inline commands (the handshake never rides them, but the
        // protocol allows them): treat one line as one command.
        let line_end = buf.iter().position(|&b| b == b'\n')?;
        let line = String::from_utf8_lossy(&buf[..line_end])
            .trim_end()
            .to_string();
        let consumed = line_end + 1;
        if line.is_empty() {
            return Some((Vec::new(), consumed));
        }
        return Some((line.split(' ').map(str::to_owned).collect(), consumed));
    }
    let mut pos = 1usize;
    let count = read_line_number(buf, &mut pos)? as usize;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        if buf.get(pos) != Some(&b'$') {
            return None;
        }
        pos += 1;
        let len = read_line_number(buf, &mut pos)? as usize;
        if buf.len() < pos + len + 2 {
            return None;
        }
        items.push(String::from_utf8_lossy(&buf[pos..pos + len]).into_owned());
        pos += len + 2; // the trailing CRLF
    }
    Some((items, pos))
}

/// Reads the decimal digits up to (and past) the CRLF at `pos`.
fn read_line_number(buf: &[u8], pos: &mut usize) -> Option<i64> {
    let line_end = buf[*pos..].iter().position(|&b| b == b'\n')? + *pos;
    let text = String::from_utf8_lossy(&buf[*pos..line_end])
        .trim_end_matches('\r')
        .to_string();
    *pos = line_end + 1;
    text.parse().ok()
}

// ── the RESP2 writers ───────────────────────────────────────────────

fn write_ok(out: &mut Vec<u8>) {
    out.extend_from_slice(b"+OK\r\n");
}

fn write_int(out: &mut Vec<u8>, n: i64) {
    out.extend_from_slice(format!(":{n}\r\n").as_bytes());
}

fn write_bulk(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(format!("${}\r\n{}\r\n", value.len(), value).as_bytes());
}

fn write_nil(out: &mut Vec<u8>) {
    out.extend_from_slice(b"$-1\r\n");
}

fn write_array_len(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(format!("*{n}\r\n").as_bytes());
}

fn write_error(out: &mut Vec<u8>, message: &str) {
    out.extend_from_slice(format!("-{message}\r\n").as_bytes());
}

// ── the command surface ─────────────────────────────────────────────

fn execute(command: &[String], store: &Arc<Mutex<Store>>, out: &mut Vec<u8>) {
    if command.is_empty() {
        return write_error(out, "ERR empty command");
    }
    let name = command[0].to_ascii_uppercase();
    let args = &command[1..];
    match (name.as_str(), args.len()) {
        ("PING", _) => out.extend_from_slice(b"+PONG\r\n"),
        ("AUTH", _) | ("SELECT", _) | ("CLIENT", _) | ("HELLO", _) | ("RESET", _) => write_ok(out),
        ("FLUSHALL", _) | ("FLUSHDB", _) => {
            store.lock().unwrap().map.clear();
            write_ok(out);
        }
        ("GET", 1) => match store.lock().unwrap().get(&args[0]) {
            Some(e) => write_bulk(out, &e.value),
            None => write_nil(out),
        },
        ("SET", n) if n >= 2 => set_command(args, store, out),
        ("SETEX", 3) => {
            let Ok(ttl) = args[1].parse::<u64>() else {
                return write_error(out, "ERR value is not an integer or out of range");
            };
            store
                .lock()
                .unwrap()
                .set(args[0].clone(), args[2].clone(), Some(ttl));
            write_ok(out);
        }
        ("DEL", _) => {
            let mut store = store.lock().unwrap();
            let mut removed = 0;
            for key in args {
                if store.map.remove(key).is_some() {
                    removed += 1;
                }
            }
            write_int(out, removed);
        }
        ("EXISTS", _) => {
            let mut store = store.lock().unwrap();
            let mut present = 0;
            for key in args {
                if store.get(key).is_some() {
                    present += 1;
                }
            }
            write_int(out, present);
        }
        ("TTL", 1) => {
            let store = store.lock().unwrap();
            write_int(out, store.ttl_secs(&args[0]));
        }
        ("PTTL", 1) => {
            let store = store.lock().unwrap();
            let secs = store.ttl_secs(&args[0]);
            write_int(out, if secs > 0 { secs * 1000 } else { secs });
        }
        ("EXPIRE", 2) => {
            let Ok(secs) = args[1].parse::<u64>() else {
                return write_error(out, "ERR value is not an integer or out of range");
            };
            let mut store = store.lock().unwrap();
            let present = store.get(&args[0]).is_some();
            if present {
                if let Some(e) = store.map.get_mut(&args[0]) {
                    e.expires_at = Some(Instant::now() + Duration::from_secs(secs.max(1)));
                }
                write_int(out, 1);
            } else {
                write_int(out, 0);
            }
        }
        ("INCR", 1) | ("DECR", 1) => {
            let mut store = store.lock().unwrap();
            let sign = if name == "INCR" { 1i64 } else { -1 };
            let current = store
                .get(&args[0])
                .and_then(|e| e.value.parse::<i64>().ok())
                .unwrap_or(0);
            let next = current + sign;
            let ttl = store.map.get(&args[0]).and_then(|e| e.expires_at);
            store.set(args[0].clone(), next.to_string(), None);
            if let Some(e) = store.map.get_mut(&args[0]) {
                e.expires_at = ttl;
            }
            write_int(out, next);
        }
        ("MGET", n) => {
            let mut store = store.lock().unwrap();
            write_array_len(out, n);
            for key in args {
                match store.get(key) {
                    Some(e) => write_bulk(out, &e.value),
                    None => write_nil(out),
                }
            }
        }
        ("KEYS", 1) => {
            let keys = store.lock().unwrap().matching(&args[0]);
            write_array_len(out, keys.len());
            for key in &keys {
                write_bulk(out, key);
            }
        }
        ("SCAN", n) if n >= 1 => scan_command(args, store, out),
        ("EVAL", n) if n >= 2 => eval_command(
            &args[0],
            args[1].parse().unwrap_or(0),
            &args[2..],
            store,
            out,
        ),
        ("EVALSHA", n) if n >= 2 => {
            let source = store.lock().unwrap().scripts.get(&args[0]).cloned();
            match source {
                Some(source) => eval_command(
                    &source,
                    args[1].parse().unwrap_or(0),
                    &args[2..],
                    store,
                    out,
                ),
                None => write_error(out, "NOSCRIPT no matching script"),
            }
        }
        ("SCRIPT", 2) if args[0].eq_ignore_ascii_case("LOAD") => {
            let hash = sha1_smol::Sha1::from(args[1].as_bytes())
                .digest()
                .to_string();
            store
                .lock()
                .unwrap()
                .scripts
                .insert(hash.clone(), args[1].clone());
            write_bulk(out, &hash);
        }
        ("DBSIZE", 0) => {
            let n = store.lock().unwrap().map.len();
            write_int(out, n as i64);
        }
        _ => write_error(out, &format!("ERR unknown command '{name}'")),
    }
}

/// `SET key value [EX secs | PX millis] [NX | XX]` — the subset
/// `redis-rs`' `set_ex` (and the deployment's calls) emit.
fn set_command(args: &[String], store: &Arc<Mutex<Store>>, out: &mut Vec<u8>) {
    let (key, value) = (&args[0], &args[1]);
    let mut ttl: Option<u64> = None;
    let mut nx = false;
    let mut xx = false;
    let mut i = 2;
    while i < args.len() {
        match args[i].to_ascii_uppercase().as_str() {
            "EX" => match args.get(i + 1).and_then(|v| v.parse::<u64>().ok()) {
                Some(secs) => {
                    ttl = Some(secs);
                    i += 2;
                }
                None => return write_error(out, "ERR invalid expire"),
            },
            "PX" => match args.get(i + 1).and_then(|v| v.parse::<u64>().ok()) {
                Some(millis) => {
                    ttl = Some((millis / 1000).max(1));
                    i += 2;
                }
                None => return write_error(out, "ERR invalid expire"),
            },
            "NX" => {
                nx = true;
                i += 1;
            }
            "XX" => {
                xx = true;
                i += 1;
            }
            _ => return write_error(out, "ERR unsupported SET option"),
        }
    }
    let mut store = store.lock().unwrap();
    let present = store.get(key).is_some();
    if nx && present {
        return write_nil(out);
    }
    if xx && !present {
        return write_nil(out);
    }
    store.set(key.clone(), value.clone(), ttl);
    write_ok(out);
}

/// `SCAN cursor [MATCH pattern] [COUNT n]` — a full pass per call
/// (the cursor always answers 0; the deployment's walks terminate on
/// it).
fn scan_command(args: &[String], store: &Arc<Mutex<Store>>, out: &mut Vec<u8>) {
    let mut pattern = "*".to_string();
    let mut i = 1;
    while i + 1 < args.len() {
        if args[i].eq_ignore_ascii_case("MATCH") {
            pattern = args[i + 1].clone();
            i += 2;
        } else if args[i].eq_ignore_ascii_case("COUNT") {
            i += 2;
        } else {
            i += 1;
        }
    }
    let keys = store.lock().unwrap().matching(&pattern);
    write_array_len(out, 2);
    write_bulk(out, "0");
    write_array_len(out, keys.len());
    for key in &keys {
        write_bulk(out, key);
    }
}

/// The two known scripts, recognized by their source. Arguments ride
/// Redis positions: `EVAL source nkeys key... arg...`.
fn eval_command(
    source: &str,
    num_keys: usize,
    rest: &[String],
    store: &Arc<Mutex<Store>>,
    out: &mut Vec<u8>,
) {
    let source = source.replace("\\n", "\n");
    if source.contains("rtKey") {
        // The token store's verify-and-revoke rotation:
        // KEYS[1]=rt key, KEYS[2]=at key, ARGV[1]=the presented refresh.
        let (keys, argv) = rest.split_at(num_keys.min(rest.len()));
        let (rt, at) = (
            keys.first().cloned().unwrap_or_default(),
            keys.get(1).cloned().unwrap_or_default(),
        );
        let presented = argv.first().cloned().unwrap_or_default();
        let mut store = store.lock().unwrap();
        let stored = store.get(&rt).map(|e| e.value.clone());
        if stored.as_deref() == Some(presented.as_str()) && !presented.is_empty() {
            store.map.remove(&rt);
            store.map.remove(&at);
            return write_int(out, 1);
        }
        return write_int(out, 0);
    }
    if source.contains("INCR") {
        // The login limiter's incr-if-not-locked:
        // KEYS[1]=counter, ARGV[1]=threshold, ARGV[2]=ttl.
        let (keys, argv) = rest.split_at(num_keys.min(rest.len()));
        let key = keys.first().cloned().unwrap_or_default();
        let threshold: i64 = argv
            .first()
            .and_then(|v| v.parse().ok())
            .unwrap_or(i64::MAX);
        let ttl: u64 = argv.get(1).and_then(|v| v.parse().ok()).unwrap_or(900);
        let mut store = store.lock().unwrap();
        let current = store
            .get(&key)
            .and_then(|e| e.value.parse::<i64>().ok())
            .unwrap_or(0);
        if current >= threshold {
            write_array_len(out, 2);
            write_int(out, 1);
            return write_int(out, current);
        }
        let next = current + 1;
        let fresh = current == 0;
        let existing_ttl = store.map.get(&key).and_then(|e| e.expires_at);
        store.set(key.clone(), next.to_string(), None);
        if fresh {
            if let Some(e) = store.map.get_mut(&key) {
                e.expires_at = Some(Instant::now() + Duration::from_secs(ttl.max(1)));
            }
        } else if let Some(e) = store.map.get_mut(&key) {
            e.expires_at = existing_ttl;
        }
        write_array_len(out, 2);
        write_int(out, 0);
        return write_int(out, next);
    }
    write_error(out, "ERR test fake implements only the two known scripts");
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis::AsyncCommands as _;

    async fn connected() -> (FakeRedis, redis::aio::ConnectionManager) {
        let fake = FakeRedis::start().await;
        let manager = fake.manager().await;
        (fake, manager)
    }

    #[tokio::test]
    async fn the_string_family_round_trips() {
        let (fake, mut conn) = connected().await;
        let _: () = conn.set_ex("k1", "v1", 60).await.unwrap();
        assert_eq!(fake.get("k1").as_deref(), Some("v1"));
        let got: Option<String> = conn.get("k1").await.unwrap();
        assert_eq!(got.as_deref(), Some("v1"));
        let ttl: i64 = conn.ttl("k1").await.unwrap();
        assert!((55..=60).contains(&ttl), "ttl {ttl}");
        let n: i64 = conn.exists("k1").await.unwrap();
        assert_eq!(n, 1);
        // A persistent SET (no TTL) answers -1.
        let _: () = conn.set("k2", "v2").await.unwrap();
        assert_eq!(fake.ttl("k2"), -1);
        // Missing keys answer nil and -2.
        let got: Option<String> = conn.get("nope").await.unwrap();
        assert_eq!(got, None);
        assert_eq!(fake.ttl("nope"), -2);
        // DEL and EXISTS count.
        let n: i64 = conn.del(vec!["k1", "k2", "ghost"]).await.unwrap();
        assert_eq!(n, 2);
        assert!(!fake.exists("k1"));
    }

    #[tokio::test]
    async fn mget_walks_and_the_scan_terminates() {
        let (fake, mut conn) = connected().await;
        for (k, v) in [("a:1", "x"), ("a:2", "y"), ("b:3", "z")] {
            let _: () = conn.set(k, v).await.unwrap();
        }
        let got: Vec<Option<String>> = conn.mget(&["a:1", "b:3", "ghost"]).await.unwrap();
        assert_eq!(got[0].as_deref(), Some("x"));
        assert_eq!(got[1].as_deref(), Some("z"));
        assert_eq!(got[2], None);

        // The token store's walk shape: cursor loop until 0.
        let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(0)
            .arg("MATCH")
            .arg("a:*")
            .arg("COUNT")
            .arg(100)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(next, 0);
        assert_eq!(keys, ["a:1", "a:2"]);
        assert!(fake.get("b:3").is_some());
    }

    #[tokio::test]
    async fn the_rotation_script_verifies_and_revokes_atomically() {
        let (fake, mut conn) = connected().await;
        let _: () = conn.set_ex("gwc:rt:0:7:j", "rt-good", 60).await.unwrap();
        let _: () = conn.set_ex("gwc:at:0:7:j", "at", 60).await.unwrap();
        let script = redis::Script::new(
            r#"
local rtKey = KEYS[1]
local atKey = KEYS[2]
local refreshToken = ARGV[1]
local stored = redis.call('GET', rtKey)
if not stored or stored ~= refreshToken then
    return 0
end
redis.call('DEL', rtKey)
redis.call('DEL', atKey)
return 1
"#,
        );
        // The wrong refresh: nothing moves.
        let hit: i64 = script
            .key("gwc:rt:0:7:j")
            .key("gwc:at:0:7:j")
            .arg("rt-bad")
            .invoke_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(hit, 0);
        assert!(fake.exists("gwc:rt:0:7:j"));
        // The right refresh: both rows go.
        let hit: i64 = script
            .key("gwc:rt:0:7:j")
            .key("gwc:at:0:7:j")
            .arg("rt-good")
            .invoke_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(hit, 1);
        assert!(!fake.exists("gwc:rt:0:7:j"));
        assert!(!fake.exists("gwc:at:0:7:j"));
    }

    #[tokio::test]
    async fn the_limiter_script_incrs_freezes_at_the_threshold_and_expires() {
        let (fake, mut conn) = connected().await;
        let script = redis::Script::new(
            r#"
local key = KEYS[1]
local threshold = tonumber(ARGV[1])
local ttl = tonumber(ARGV[2])
local current = tonumber(redis.call('GET', key) or "0")
if current >= threshold then
    return {1, current}
end
current = redis.call('INCR', key)
if current == 1 then
    redis.call('EXPIRE', key, ttl)
end
return {0, current}
"#,
        );
        let mut last = (0, 0);
        for _ in 0..5 {
            last = script
                .key("cms:login:fail:ip:1.2.3.4")
                .arg(5)
                .arg(900)
                .invoke_async(&mut conn)
                .await
                .unwrap();
        }
        assert_eq!(
            last,
            (0, 5),
            "the fifth failure increments to the threshold"
        );
        // At/above the threshold the counter freezes.
        let frozen: (i64, i64) = script
            .key("cms:login:fail:ip:1.2.3.4")
            .arg(5)
            .arg(900)
            .invoke_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(frozen, (1, 5));
        // The first write carried the TTL.
        let ttl = fake.ttl("cms:login:fail:ip:1.2.3.4");
        assert!((800..=900).contains(&ttl), "ttl {ttl}");
        // A fresh key answers (0, 1).
        let first: (i64, i64) = script
            .key("cms:login:fail:ip:5.6.7.8")
            .arg(5)
            .arg(900)
            .invoke_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(first, (0, 1));
    }

    #[tokio::test]
    async fn unknown_commands_error_and_the_handshake_is_quiet() {
        let (fake, mut conn) = connected().await;
        let _: redis::Value = redis::cmd("CLIENT")
            .arg("SETINFO")
            .arg("LIB-NAME")
            .arg("x")
            .query_async(&mut conn)
            .await
            .unwrap();
        let err = redis::cmd("NOSUCH")
            .query_async::<()>(&mut conn)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown command"), "{err}");
        let _ = &fake;
    }

    #[tokio::test]
    async fn lazy_expiry_drops_expired_rows() {
        let (fake, mut conn) = connected().await;
        let _: () = conn.set_ex("short", "v", 1).await.unwrap();
        let _: () = conn.set("hold", "v").await.unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let got: Option<String> = conn.get("short").await.unwrap();
        assert_eq!(got, None);
        assert_eq!(fake.ttl("short"), -2);
        assert!(fake.exists("hold"));
    }
}
