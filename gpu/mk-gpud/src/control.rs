// SPDX-License-Identifier: Apache-2.0
//! The control socket: PROTOCOL.md has the protocol, and this what its messages
//! look like and who gets them

use nix::errno::Errno;
use nix::sys::socket::{
    accept4, bind, connect, listen, recv, sendmsg, socket, AddressFamily, Backlog, ControlMessage,
    MsgFlags, SockFlag, SockType, UnixAddr,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IoSlice};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const PROTOCOL: u32 = 2;
const MAX_MESSAGE: usize = 65536;
const MAX_CLIENTS: usize = 16;

/// Why a request was not executed
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub code: i32,
    pub message: String,
}

impl Refusal {
    fn new(code: i32, message: impl ToString) -> Refusal {
        let message = message.to_string();
        Refusal { code, message }
    }

    fn no_request(message: impl ToString) -> Refusal {
        Refusal::new(-32600, message)
    }

    pub fn invalid(message: impl ToString) -> Refusal {
        Refusal::new(-32602, message)
    }

    /// It is so, or somebody else has it
    pub fn already(message: impl ToString) -> Refusal {
        Refusal::new(1, message)
    }

    pub fn absent(message: impl ToString) -> Refusal {
        Refusal::new(2, message)
    }

    pub fn unsupported(message: impl ToString) -> Refusal {
        Refusal::new(3, message)
    }

    /// The host does not do it
    pub fn failed(message: impl ToString) -> Refusal {
        Refusal::new(4, message)
    }
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Nothing {}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub output: usize,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Connect {
    pub output: usize,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub code: u16,
    pub pressed: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Move {
    pub output: usize,
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Button {
    pub output: usize,
    pub code: u16,
    pub pressed: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Scroll {
    pub output: usize,
    #[serde(default)]
    pub vertical: i32,
    #[serde(default)]
    pub horizontal: i32,
    /// Both are in 120ths of a click
    #[serde(default)]
    pub fine: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub output: usize,
    pub buffer: u32,
}

#[derive(Debug, PartialEq)]
pub enum Method {
    Status,
    Connect(Connect),
    Disconnect(Output),
    Capture(Output),
    Watch(Output),
    Unwatch(Output),
    Release(Release),
    Leave(Output),
    TakeScreen,
    ReleaseScreen,
    Key(Key),
    Move(Move),
    Button(Button),
    Scroll(Scroll),
}

impl Method {
    fn parse(name: &str, params: Map<String, Value>) -> Result<Method, Refusal> {
        fn read<T: DeserializeOwned>(params: Map<String, Value>) -> Result<T, Refusal> {
            serde_json::from_value(params.into()).map_err(Refusal::invalid)
        }
        let method = match name {
            "status" => read(params).map(|Nothing {}| Method::Status)?,
            "output.connect" => Method::Connect(read(params)?),
            "output.disconnect" => Method::Disconnect(read(params)?),
            "output.capture" => Method::Capture(read(params)?),
            "output.watch" => Method::Watch(read(params)?),
            "output.unwatch" => Method::Unwatch(read(params)?),
            "output.release" => Method::Release(read(params)?),
            "input.leave" => Method::Leave(read(params)?),
            "screen.take" => read(params).map(|Nothing {}| Method::TakeScreen)?,
            "screen.release" => read(params).map(|Nothing {}| Method::ReleaseScreen)?,
            "input.key" => Method::Key(read(params)?),
            "input.move" => Method::Move(read(params)?),
            "input.button" => Method::Button(read(params)?),
            "input.scroll" => Method::Scroll(read(params)?),
            _ => return Err(Refusal::new(-32601, format!("no method {name}"))),
        };
        match &method {
            Method::Move(m) if m.x.max(m.y) >= crate::input::RANGE => {
                return Err(Refusal::invalid("a position outside the output"));
            }
            _ => {}
        }
        Ok(method)
    }
}

/// A message from a client: its id if it wants an answer, and what it asks for
#[derive(Debug, PartialEq)]
pub struct Request {
    pub id: Option<Value>,
    pub method: Result<Method, Refusal>,
}

impl Request {
    pub fn parse(message: &[u8]) -> Request {
        let refuse = |refusal| Request {
            id: Some(Value::Null),
            method: Err(refusal),
        };
        let mut object: Map<String, Value> = match serde_json::from_slice(message) {
            Ok(Value::Object(object)) => object,
            Ok(_) => return refuse(Refusal::no_request("a request is an object")),
            Err(e) => return refuse(Refusal::new(-32700, e)),
        };
        let id = object.remove("id");
        if id
            .as_ref()
            .is_some_and(|i| !i.is_string() && !i.is_number())
        {
            return refuse(Refusal::no_request("an id is a string or a number"));
        }
        let version = object.remove("jsonrpc");
        let name = object.remove("method");
        let params = object.remove("params");
        let method = || {
            if version != Some("2.0".into()) || !object.is_empty() {
                return Err(Refusal::no_request("no JSON-RPC 2.0"));
            }
            let Some(Value::String(name)) = name else {
                return Err(Refusal::no_request("no method"));
            };
            match params {
                None => Method::parse(&name, Map::new()),
                Some(Value::Object(params)) => Method::parse(&name, params),
                Some(_) => Err(Refusal::invalid("params are an object")),
            }
        };
        let method = method();
        // Without a method it is not even a request that wants no answer
        match (&method, id) {
            (Err(Refusal { code: -32600, .. }), None) => refuse(method.unwrap_err()),
            (_, id) => Request { id, method },
        }
    }
}

pub fn answer(id: &Value, result: Result<Value, Refusal>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(Refusal { code, message }) => {
            let error = json!({"code": code, "message": message});
            json!({"jsonrpc": "2.0", "id": id, "error": error})
        }
    }
}

/// The listening socket, and the clients by the order they came in
pub struct Server {
    path: PathBuf,
    socket: OwnedFd,
    clients: BTreeMap<u64, OwnedFd>,
    count: u64,
}

fn seqpacket() -> nix::Result<OwnedFd> {
    let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
    socket(AddressFamily::Unix, SockType::SeqPacket, flags, None)
}

impl Server {
    pub fn new(path: &Path) -> io::Result<Server> {
        let address = UnixAddr::new(path)?;
        let socket = seqpacket()?;
        // One that nobody listens to is what a daemon has left that was killed
        let is_socket = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket());
        let connected = connect(seqpacket()?.as_raw_fd(), &address);
        if is_socket && connected == Err(Errno::ECONNREFUSED) {
            fs::remove_file(path)?;
        }
        bind(socket.as_raw_fd(), &address)?;
        let server = Server {
            path: path.to_path_buf(),
            socket,
            clients: BTreeMap::new(),
            count: 0,
        };
        // Nobody can connect before listen()
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listen(&server.socket, Backlog::new(MAX_CLIENTS as i32)?)?;
        Ok(server)
    }

    pub fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        let clients = self.clients.values().map(AsFd::as_fd);
        std::iter::once(self.socket.as_fd()).chain(clients)
    }

    /// Greet new clients, and return who there is
    pub fn accept(&mut self) -> Vec<u64> {
        let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
        while let Ok(fd) = accept4(self.socket.as_raw_fd(), flags) {
            // SAFETY: a new descriptor, which is ours
            let client = unsafe { OwnedFd::from_raw_fd(fd) };
            if self.clients.len() < MAX_CLIENTS {
                self.count += 1;
                self.clients.insert(self.count, client);
                let server = concat!("mk-gpud ", env!("CARGO_PKG_VERSION"));
                let hello = json!({"protocol": PROTOCOL, "server": server});
                self.send(self.count, &event("hello", hello), &[]);
            }
        }
        self.clients.keys().copied().collect()
    }

    pub fn has(&self, client: u64) -> bool {
        self.clients.contains_key(&client)
    }

    /// The next request of a client, if there is one
    pub fn receive(&mut self, client: u64) -> Option<Request> {
        let socket = self.clients.get(&client)?;
        let mut message = vec![0; MAX_MESSAGE];
        // The real length, even if there is no room for it
        match recv(socket.as_raw_fd(), &mut message, MsgFlags::MSG_TRUNC) {
            Ok(n @ 1..=MAX_MESSAGE) => Some(Request::parse(&message[..n])),
            Ok(1..) => Some(Request {
                id: Some(Value::Null),
                method: Err(Refusal::no_request("too long a message")),
            }),
            Err(Errno::EAGAIN | Errno::EINTR) => None,
            Ok(0) | Err(_) => {
                self.clients.remove(&client);
                None
            }
        }
    }

    /// One that does not take it, whatever the reason, is no client any more
    pub fn send(&mut self, client: u64, message: &Value, files: &[BorrowedFd]) {
        let Some(socket) = self.clients.get(&client) else {
            return;
        };
        let text = message.to_string();
        let fds: Vec<_> = files.iter().map(|f| f.as_raw_fd()).collect();
        let rights = [ControlMessage::ScmRights(&fds)];
        let rights = if fds.is_empty() { &[][..] } else { &rights };
        let iov = [IoSlice::new(text.as_bytes())];
        let flags = MsgFlags::MSG_NOSIGNAL;
        if sendmsg::<()>(socket.as_raw_fd(), &iov, rights, flags, None).is_err() {
            self.clients.remove(&client);
        }
    }

    /// Tell everybody
    pub fn tell(&mut self, name: &str, params: Value) {
        let message = event(name, params);
        for client in self.clients.keys().copied().collect::<Vec<_>>() {
            self.send(client, &message, &[]);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn event(name: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": name, "params": params})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Request {
        Request::parse(text.as_bytes())
    }

    fn code(text: &str) -> (Option<Value>, i32) {
        let request = parse(text);
        (request.id, request.method.unwrap_err().code)
    }

    #[test]
    fn requests_are_understood() {
        let request = parse(
            r#"{"jsonrpc":"2.0","id":"a","method":"output.connect",
                "params":{"output":1,"width":800,"height":600}}"#,
        );
        assert_eq!(request.id, Some("a".into()));
        let output = Connect {
            output: 1,
            width: 800,
            height: 600,
        };
        assert_eq!(request.method, Ok(Method::Connect(output)));
        let request = parse(r#"{"jsonrpc":"2.0","method":"status"}"#);
        assert_eq!((request.id, request.method), (None, Ok(Method::Status)));
    }

    #[test]
    fn bad_requests_are_refused_with_the_right_code() {
        let null = || Some(Value::Null);
        for text in ["", "{", "\u{0}", "{}{}"] {
            assert_eq!(code(text), (null(), -32700), "{text}");
        }
        for text in [
            "[]",
            "7",
            "{}",
            r#"{"jsonrpc":"2.0"}"#,
            r#"{"jsonrpc":"2.0","id":null,"method":"status"}"#,
            r#"{"jsonrpc":"2.0","id":[1],"method":"status"}"#,
            r#"{"method":"status"}"#,
            r#"[{"jsonrpc":"2.0","id":1,"method":"status"}]"#,
        ] {
            assert_eq!(code(text), (null(), -32600), "{text}");
        }
        let with_id = |rest: &str| format!(r#"{{"jsonrpc":"2.0","id":5,{rest}}}"#);
        for rest in [r#""method":7"#, r#""method":"status","extra":1"#] {
            assert_eq!(code(&with_id(rest)), (Some(5.into()), -32600), "{rest}");
        }
        assert_eq!(
            code(&with_id(r#""method":"fly""#)),
            (Some(5.into()), -32601)
        );
        for (method, params) in [
            ("status", r#"{"verbose":true}"#),
            ("status", "[]"),
            ("status", "null"),
            ("output.connect", r#"{"output":1,"width":800}"#),
            ("output.capture", r#"{"output":-1}"#),
            ("output.capture", r#"{"output":1.5}"#),
            ("output.release", r#"{"output":1}"#),
            ("input.move", r#"{"output":0,"x":32768,"y":0}"#),
            ("input.key", r#"{"code":30,"pressed":1}"#),
        ] {
            let text = with_id(&format!(r#""method":"{method}","params":{params}"#));
            assert_eq!(code(&text), (Some(5.into()), -32602), "{text}");
        }
        // It wants no answer, not even this one
        let text = r#"{"jsonrpc":"2.0","method":"fly"}"#;
        assert_eq!(code(text), (None, -32601));
    }

    struct Client(OwnedFd);

    impl Client {
        fn new(path: &Path) -> Client {
            let client = seqpacket().unwrap();
            connect(client.as_raw_fd(), &UnixAddr::new(path).unwrap()).unwrap();
            Client(client)
        }

        fn send(&self, message: &[u8]) {
            let sent = nix::sys::socket::send(self.0.as_raw_fd(), message, MsgFlags::empty());
            assert_eq!(sent, Ok(message.len()));
        }

        fn read(&self) -> nix::Result<Value> {
            let mut message = vec![0; MAX_MESSAGE];
            let n = recv(self.0.as_raw_fd(), &mut message, MsgFlags::empty())?;
            Ok(serde_json::from_slice(&message[..n]).unwrap_or_default())
        }
    }

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("mk-gpud-{}-{name}", std::process::id()))
    }

    #[test]
    fn clients_come_and_go() {
        let path = path("clients");
        let mut server = Server::new(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let (a, b) = (Client::new(&path), Client::new(&path));
        let ids = server.accept();
        assert_eq!(ids.len(), 2);
        for client in [&a, &b] {
            let hello = client.read().unwrap();
            assert_eq!(hello["method"], "hello");
            assert_eq!(hello["params"]["protocol"], PROTOCOL);
        }
        a.send(br#"{"jsonrpc":"2.0","id":1,"method":"status"}"#);
        assert_eq!(server.receive(ids[1]), None);
        let request = server.receive(ids[0]).unwrap();
        assert_eq!(request.method, Ok(Method::Status));
        assert_eq!(server.receive(ids[0]), None);
        a.send(&vec![b' '; MAX_MESSAGE + 1]);
        let refusal = server.receive(ids[0]).unwrap().method.unwrap_err();
        assert_eq!(refusal.code, -32600);
        drop(b);
        assert_eq!(server.receive(ids[1]), None);
        assert_eq!(server.accept(), ids[..1]);
        server.tell("screen.requested", json!({}));
        assert_eq!(a.read().unwrap()["method"], "screen.requested");
        drop(server);
        assert_eq!(a.read(), Ok(Value::Null), "the end");
        assert!(!path.exists());
    }

    #[test]
    fn who_does_not_read_is_dropped() {
        let path = path("silent");
        let mut server = Server::new(&path).unwrap();
        let (silent, reader) = (Client::new(&path), Client::new(&path));
        server.accept();
        for _ in 0..10000 {
            server.tell("screen.requested", json!({}));
            while reader.read().is_ok() {}
        }
        assert_eq!(server.clients.len(), 1);
        assert_eq!(silent.read().unwrap()["method"], "hello");
    }

    #[test]
    fn only_a_dead_socket_is_replaced() {
        let path = path("stale");
        let server = Server::new(&path).unwrap();
        assert!(Server::new(&path).is_err());
        assert!(path.exists());
        // As after a SIGKILL
        let mut server = std::mem::ManuallyDrop::new(server);
        // SAFETY: neither is used again
        unsafe { std::ptr::drop_in_place(&mut server.socket) };
        drop(Server::new(&path).unwrap());
        fs::write(&path, "a file").unwrap();
        assert!(Server::new(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"a file");
        fs::remove_file(&path).unwrap();
    }
}
