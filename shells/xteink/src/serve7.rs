//! The servers of interface 7 (`core.net` `serve`, `docs/abi/network.md` 5):
//! the connections of `serve` (a few sockets waiting per server, one request
//! on each, its head read by `paperpaw_http::server`) with core deciding on
//! each request and owning every number: the shell reports a head and is told
//! to accept it (with the storage path its body goes to), refuse it with a
//! status, or wait; it appends the body there as it comes and reports how far
//! it is; the answer comes from core (`reply`), a file read from storage as
//! the connection takes it, so neither a large upload nor a large download
//! needs to fit in memory.
//!
//! Nothing here calls into core: [`Servers7::poll`] returns what happened as
//! [`Event`]s, the caller reports them after it let go of its tables, and
//! hands core's decisions back as [`Verdict`]s at the next step.

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use paperpaw_http::server as http;
use paperpaw_platform::{Instant, Storage};
use smoltcp::socket::tcp;

use crate::net::{Handle, Net};
use crate::serve::{
    ANSWER_MS, BUFFERS, CLOSE_MS, HEAD_MS, MORE_PORTS, SLOTS, STALL_MS, drop_received, lost,
    part_done,
};
use crate::tls;
use crate::tls_server::Identity;
use crate::tls_slots::Waiter;

/// Bytes of a request's body gathered before they are appended to its file
/// (the 4 KiB the request reserved from the pool).
const PART: usize = 4096;
/// How long a head waits before it is asked about again after core said wait.
const ASK_AGAIN_MS: u64 = 250;

/// What a request's head said.
#[derive(Clone)]
pub struct Head {
    pub method: String,
    pub target: String,
    /// The bytes of the body that follow (0 for none).
    pub length: u64,
    pub chunked: bool,
    /// The head's own bytes.
    pub head_len: u32,
}

/// What the servers have to tell core.
pub enum Event {
    /// A head came on connection `conn` of `server`.
    Head { server: u32, conn: u32, head: Head },
    /// `added` more bytes of the body of `request` were written (`received` in
    /// all).
    Body {
        request: u32,
        received: u64,
        added: u64,
    },
    /// The body of `request` is whole.
    Whole { request: u32, total: u64 },
    /// The connection of `request` ended.
    Gone { request: u32 },
}

/// What a verdict of core is about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// The head on a connection.
    Conn(u32),
    /// A request's body or end.
    Request(u32),
}

/// Core's decision.
pub enum Verdict {
    /// Receive the body at `path`.
    Accept { request: u32, path: String },
    /// Answer with this status and close.
    Reject(u32),
    /// Ask again in a moment.
    Busy,
    /// The request or server is gone in core: the connection ends.
    Drop,
}

/// The answer to a request, owned.
pub struct Reply {
    pub request: u32,
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// A file to send: its path and its size, where core found it.
    pub file: Option<(String, Option<u64>)>,
}

struct File {
    path: String,
    size: u64,
}

enum Phase {
    /// Waiting for a connection.
    Listening,
    /// Reading the request's head: what came so far.
    Head(Vec<u8>),
    /// Core was told of the head and decides; `first` is what came after the
    /// head.
    Asking {
        head: Head,
        first: Vec<u8>,
        /// The head is with core (else it is told when `ask_at` comes).
        told: bool,
        ask_at: u64,
    },
    /// Writing the body to `path`.
    Receiving {
        request: u32,
        path: String,
        left: u64,
        received: u64,
        part: Vec<u8>,
    },
    /// Core has the request and is to answer.
    Answer { request: u32 },
    /// Sending the answer's head (and body), then the file, if any.
    Sending {
        out: Vec<u8>,
        sent: usize,
        file: Option<File>,
        at: u64,
        request: Option<u32>,
    },
    /// Sent; waiting for the connection to close.
    Closing,
}

struct Slot {
    id: u32,
    socket: Handle,
    phase: Phase,
    /// When the phase started, or last made progress.
    since: u64,
    /// The connection's TLS, on a secure server, from its connection on.
    secure: Option<Box<Secure>>,
}

struct Server {
    number: u32,
    port: u16,
    slots: Vec<Slot>,
    /// It serves HTTPS (`docs/abi/network.md` 5.4).
    secure: bool,
}

/// The servers of all plugins.
#[derive(Default)]
pub struct Servers7 {
    servers: Vec<Server>,
    next_conn: u32,
    /// The network the servers listen on.
    generation: u32,
    /// The key and certificate of the secure servers, once one was asked for.
    identity: Option<Rc<Identity>>,
}

/// Plain bytes decrypted ahead of what a connection takes, at most.
const PLAIN_MAX: usize = 4096;
/// Plain bytes read from or written to TLS at a time: one record, which
/// always fits the session's output (`tls::OUT_LIMIT`) once that is empty.
const TLS_PART: usize = 1024;

/// A connection's TLS on a secure server: it waits for one of the device's
/// TLS sessions (`tls_slots`), shakes hands, then the phases read and write
/// plain bytes through [`Io`] as they do over plain TCP.
struct Secure {
    /// In line for a session, until it has one.
    waiter: Waiter,
    session: Option<Box<tls::Session>>,
    /// Plain bytes decrypted and not yet taken.
    plain: Vec<u8>,
    /// TLS failed: the connection is as good as lost.
    failed: bool,
    /// Close the connection once the session's last bytes went.
    closing: bool,
}

impl Secure {
    fn new() -> Self {
        Self {
            waiter: Waiter::ask(),
            session: None,
            plain: Vec::new(),
            failed: false,
            closing: false,
        }
    }

    /// Moves the encrypted bytes between `socket` and the session, the
    /// handshake on, and decrypts what came; takes a session first.
    fn pump(&mut self, socket: &mut tcp::Socket<'_>, identity: Option<&Rc<Identity>>) {
        if self.failed {
            return;
        }
        if self.session.is_none() {
            let Some(identity) = identity else {
                self.failed = true;
                return;
            };
            let Some(slot) = self.waiter.take() else {
                return;
            };
            match crate::tls_server::session(identity.clone(), slot).map(Box::new) {
                Ok(session) => self.session = Some(session),
                Err(e) => {
                    log::warn!("serve: no secure session ({e:?})");
                    self.failed = true;
                    return;
                }
            }
        }
        let Some(session) = self.session.as_deref_mut() else {
            return;
        };
        while session.room() > 0 && socket.can_recv() {
            let got = socket.recv(|data| {
                let n = data.len().min(session.room());
                session.feed(&data[..n]);
                (n, n)
            });
            if !matches!(got, Ok(n) if n > 0) {
                break;
            }
        }
        if matches!(
            socket.state(),
            tcp::State::CloseWait | tcp::State::Closed | tcp::State::TimeWait
        ) && !socket.can_recv()
        {
            session.ended();
        }
        match session.handshake() {
            Ok(true) => {
                let mut part = [0u8; TLS_PART];
                while self.plain.len() < PLAIN_MAX {
                    let room = (PLAIN_MAX - self.plain.len()).min(TLS_PART);
                    match session.read(&mut part[..room]) {
                        Ok(tls::Read::Data(n)) => {
                            if self.plain.try_reserve(n).is_err() {
                                self.failed = true;
                                break;
                            }
                            self.plain.extend_from_slice(&part[..n]);
                        }
                        Ok(tls::Read::Wait | tls::Read::Closed) => break,
                        Err(e) => {
                            log::info!("serve: secure read failed ({e:?})");
                            self.failed = true;
                            break;
                        }
                    }
                }
            }
            Ok(false) => {}
            Err(e) => {
                log::info!("serve: secure handshake failed ({e:?})");
                self.failed = true;
            }
        }
        self.flush(socket);
    }

    /// Sends what the session gave to send, as far as the socket takes it;
    /// closes the connection once all went, if asked to.
    fn flush(&mut self, socket: &mut tcp::Socket<'_>) {
        let Some(session) = self.session.as_deref_mut() else {
            return;
        };
        let output = session.output();
        if !output.is_empty() && socket.can_send() {
            match socket.send_slice(output) {
                Ok(n) => session.sent(n),
                Err(_) => self.failed = true,
            }
        }
        if self.closing && session.output().is_empty() {
            socket.close();
            self.closing = false;
        }
    }

    /// Bytes the session holds to send.
    fn pending(&self) -> usize {
        self.session.as_deref().map_or(0, |s| s.output().len())
    }
}

/// What a phase reads and writes through: the socket itself, or the TLS
/// over it.
struct Io<'a, 's> {
    socket: &'a mut tcp::Socket<'s>,
    secure: Option<&'a mut Secure>,
}

impl Io<'_, '_> {
    fn can_recv(&self) -> bool {
        match &self.secure {
            Some(secure) => !secure.plain.is_empty(),
            None => self.socket.can_recv(),
        }
    }

    /// Gives `take` the bytes that came; it says how many it took.
    fn recv(&mut self, take: impl FnOnce(&[u8]) -> usize) -> usize {
        match self.secure.as_deref_mut() {
            Some(secure) => {
                let n = take(&secure.plain).min(secure.plain.len());
                secure.plain.drain(..n);
                n
            }
            None => self
                .socket
                .recv(|data| {
                    let n = take(data);
                    (n, n)
                })
                .unwrap_or(0),
        }
    }

    /// Drops what comes (after the request: the answer goes out).
    fn drop_received(&mut self) {
        match self.secure.as_deref_mut() {
            Some(secure) => secure.plain.clear(),
            None => drop_received(self.socket),
        }
    }

    fn can_send(&self) -> bool {
        match &self.secure {
            Some(secure) => {
                !secure.failed
                    && secure
                        .session
                        .as_deref()
                        .is_some_and(|s| s.output().is_empty())
                    && self.socket.can_send()
            }
            None => self.socket.can_send(),
        }
    }

    /// Sends from `data`; how many bytes went (0 for none now).
    fn send_slice(&mut self, data: &[u8]) -> usize {
        match self.secure.as_deref_mut() {
            Some(secure) => {
                let part = &data[..data.len().min(TLS_PART)];
                let written = secure
                    .session
                    .as_deref_mut()
                    .map_or(Ok(0), |s| s.write(part));
                let n = written.unwrap_or_else(|_| {
                    secure.failed = true;
                    0
                });
                secure.flush(self.socket);
                n
            }
            None => self.socket.send_slice(data).unwrap_or(0),
        }
    }

    /// Sends what `fill` writes into the room given; `None` where it could
    /// not (`fill` said so, or the connection failed).
    fn send_with(&mut self, fill: impl FnOnce(&mut [u8]) -> Option<usize>) -> Option<usize> {
        match self.secure.as_deref_mut() {
            Some(secure) => {
                let mut part = [0u8; TLS_PART];
                let n = fill(&mut part)?;
                let session = secure.session.as_deref_mut()?;
                // The output is empty (`can_send`): a part goes whole.
                let written = session.write(&part[..n]).ok();
                secure.flush(self.socket);
                if written == Some(n) {
                    Some(n)
                } else {
                    secure.failed = true;
                    None
                }
            }
            None => self
                .socket
                .send(|room| match fill(room) {
                    Some(n) => (n, Some(n)),
                    None => (0, None),
                })
                .ok()
                .flatten(),
        }
    }

    /// Closes the connection once what was sent went.
    fn close(&mut self) {
        match self.secure.as_deref_mut() {
            Some(secure) => {
                secure.closing = true;
                secure.flush(self.socket);
            }
            None => self.socket.close(),
        }
    }

    fn lost(&self) -> bool {
        lost(self.socket) || self.secure.as_ref().is_some_and(|s| s.failed)
    }

    /// Bytes still to go out.
    fn send_queue(&self) -> usize {
        self.socket.send_queue() + self.secure.as_ref().map_or(0, |s| s.pending())
    }
}

/// Fallible copy of a string.
fn own(text: &str) -> Option<String> {
    let mut owned = String::new();
    owned.try_reserve_exact(text.len()).ok()?;
    owned.push_str(text);
    Some(owned)
}

/// `event` into `events`, or `false` where there is no room for it.
fn tell(events: &mut Vec<Event>, event: Event) -> bool {
    if events.try_reserve(1).is_ok() {
        events.push(event);
        true
    } else {
        false
    }
}

impl Servers7 {
    /// Whether a connection is moving data (or about to): the main loop comes
    /// by again soon.
    pub fn moving(&self) -> bool {
        self.servers.iter().flat_map(|s| &s.slots).any(|slot| {
            matches!(
                slot.phase,
                Phase::Head(_)
                    | Phase::Asking { .. }
                    | Phase::Receiving { .. }
                    | Phase::Sending { .. }
            ) || slot
                .secure
                .as_deref()
                .is_some_and(|s| s.closing || s.pending() > 0)
        })
    }

    /// The secure servers' key and certificate, made by the caller (it has
    /// the card and the sealer) before the first secure server listens.
    pub fn identity(&self) -> Option<&Rc<Identity>> {
        self.identity.as_ref()
    }

    /// Keeps the secure servers' key and certificate.
    #[cfg(target_arch = "xtensa")]
    pub fn set_identity(&mut self, identity: Rc<Identity>) {
        self.identity = Some(identity);
    }

    /// Whether a server is listening.
    pub fn any(&self) -> bool {
        !self.servers.is_empty()
    }

    /// The port a server of `want` would get among these servers and the
    /// `taken` ones: the first of it and the 20 after it that is free.
    pub fn free_port(&self, want: u16, taken: &[u16]) -> Option<u16> {
        let busy = |p: u16| taken.contains(&p) || self.servers.iter().any(|s| s.port == p);
        (want..=want.saturating_add(MORE_PORTS)).find(|&p| p != 0 && !busy(p))
    }

    /// Starts listening on `port` for `server`; `false` where no socket could
    /// be had (nothing is left half done).
    pub fn listen(&mut self, server: u32, port: u16, secure: bool, net: &mut Net) -> bool {
        if secure && self.identity.is_none() {
            return false;
        }
        if self.servers.is_empty() {
            self.generation = net.generation();
        }
        let mut slots = Vec::new();
        if slots.try_reserve_exact(SLOTS).is_err() || self.servers.try_reserve(1).is_err() {
            return false;
        }
        for _ in 0..SLOTS {
            match net.listen(port, BUFFERS) {
                Ok(socket) => {
                    self.next_conn = self.next_conn.wrapping_add(1);
                    slots.push(Slot {
                        id: self.next_conn,
                        socket,
                        phase: Phase::Listening,
                        since: 0,
                        secure: None,
                    });
                }
                Err(_) => break,
            }
        }
        if slots.is_empty() {
            return false;
        }
        self.servers.push(Server {
            number: server,
            port,
            slots,
            secure,
        });
        true
    }

    /// Stops `server`: its sockets go, and the requests on them end.
    pub fn stop(&mut self, server: u32, net: Option<&mut Net>, events: &mut Vec<Event>) {
        let Some(at) = self.servers.iter().position(|s| s.number == server) else {
            return;
        };
        let server = self.servers.remove(at);
        let mut net = net;
        for slot in server.slots {
            if let Some(net) = net.as_deref_mut() {
                net.release(slot.socket);
            }
            if let Some(request) = slot.request() {
                let _ = tell(events, Event::Gone { request });
            }
        }
    }

    /// The network went (or is another one now): every server ends, and no
    /// request is told (core was told the network is lost). The sockets are
    /// let go on `net` if they were opened on it.
    pub fn lost(&mut self, net: Option<&mut Net>) {
        let mut net = net.filter(|net| net.generation() == self.generation);
        for server in core::mem::take(&mut self.servers) {
            for slot in &server.slots {
                if let Some(net) = net.as_deref_mut() {
                    net.release(slot.socket);
                }
            }
        }
    }

    /// Whether the network these servers listen on is another one now.
    pub fn stale(&self, net: &Net) -> bool {
        self.any() && net.generation() != self.generation
    }

    /// The answer of core to a request: the connection sends it.
    pub fn reply(&mut self, reply: Reply, now: Instant) {
        let Some(slot) = self.slots().find(|slot| {
            matches!(
                slot.phase,
                Phase::Answer { request } | Phase::Receiving { request, .. } if request == reply.request
            )
        }) else {
            return;
        };
        let (status, file) = match reply.file {
            Some((path, Some(size))) => (reply.status, Some(File { path, size })),
            // A file that is not there: not found, whatever was asked.
            Some((_, None)) => (404, None),
            None => (reply.status, None),
        };
        let length = file.as_ref().map_or(reply.body.len() as u64, |f| f.size);
        let mut out = http::response_head(status, &reply.content_type, &reply.headers, length);
        if file.is_none() {
            // The head promised `length` bytes: where the body cannot be had,
            // the answer is 503, never a head with no body behind it.
            if out.try_reserve(reply.body.len()).is_err() {
                // Core holds the request (and its pool bytes) until it hears
                // it has gone.
                slot.refuse_told(503, Some(reply.request), now);
                return;
            }
            out.extend_from_slice(&reply.body);
        }
        slot.phase = Phase::Sending {
            out,
            sent: 0,
            file,
            at: 0,
            request: Some(reply.request),
        };
        slot.since = now.0;
    }

    /// Core ends `request`: `status` 0 drops the connection, another answers
    /// with it and closes.
    pub fn close_request(&mut self, request: u32, status: u32, net: &mut Net, now: Instant) {
        let Some(slot) = self.slots().find(|slot| slot.request() == Some(request)) else {
            return;
        };
        if status == 0 {
            slot.drop_connection(net);
        } else {
            slot.refuse(u16::try_from(status).unwrap_or(503), now);
        }
    }

    fn slots(&mut self) -> impl Iterator<Item = &mut Slot> {
        self.servers.iter_mut().flat_map(|s| s.slots.iter_mut())
    }

    /// One step for every connection: `verdicts` are core's decisions since
    /// the last step; what happened goes into `events`.
    pub fn poll(
        &mut self,
        net: &mut Net,
        storage: &dyn Storage,
        now: Instant,
        verdicts: &mut Vec<(Key, Verdict)>,
        events: &mut Vec<Event>,
    ) {
        let identity = self.identity.as_ref();
        for server in &mut self.servers {
            let number = server.number;
            let port = server.port;
            for slot in &mut server.slots {
                if server.secure {
                    slot.pump(net, identity);
                }
                slot.step(number, port, net, storage, now, verdicts, events);
            }
        }
    }
}

/// Takes core's verdict for `key` out of `verdicts`.
fn verdict(verdicts: &mut Vec<(Key, Verdict)>, key: Key) -> Option<Verdict> {
    let at = verdicts.iter().position(|(k, _)| *k == key)?;
    Some(verdicts.swap_remove(at).1)
}

impl Slot {
    /// The request core knows of on this connection, if any.
    fn request(&self) -> Option<u32> {
        match &self.phase {
            Phase::Receiving { request, .. } | Phase::Answer { request } => Some(*request),
            Phase::Sending { request, .. } => *request,
            _ => None,
        }
    }

    /// Ends the connection at once; the socket waits for the next.
    fn again(&mut self, net: &mut Net, port: u16) {
        net.listen_again(self.socket, port);
        self.phase = Phase::Listening;
        // Its TLS session goes back to the device.
        self.secure = None;
    }

    /// The connection ends without an answer (no request is told).
    fn drop_connection(&mut self, net: &mut Net) {
        // Back to listening on the same port is the server's: the slot is
        // given its port by the caller of `step`, so only mark it closing.
        net.socket(self.socket).abort();
        self.phase = Phase::Closing;
        self.secure = None;
    }

    /// What the phases read and write through.
    fn io<'a, 's>(
        socket: &'a mut tcp::Socket<'s>,
        secure: &'a mut Option<Box<Secure>>,
    ) -> Io<'a, 's> {
        Io {
            socket,
            secure: secure.as_deref_mut(),
        }
    }

    /// On a secure server: a new connection gets in line for a TLS session,
    /// and the TLS of one that has it moves on.
    fn pump(&mut self, net: &mut Net, identity: Option<&Rc<Identity>>) {
        let socket = net.socket(self.socket);
        if matches!(self.phase, Phase::Listening) && self.secure.is_none() {
            if lost(socket) {
                return;
            }
            self.secure = Some(Box::new(Secure::new()));
        }
        if let Some(secure) = self.secure.as_deref_mut() {
            secure.pump(socket, identity);
        }
    }

    /// Answers at once, without the plugin.
    fn refuse(&mut self, status: u16, now: Instant) {
        self.refuse_told(status, None, now);
    }

    /// As [`Slot::refuse`], for a request core still knows (`Some`): it hears
    /// the request has gone once the answer went (`served_gone`).
    fn refuse_told(&mut self, status: u16, request: Option<u32>, now: Instant) {
        self.phase = Phase::Sending {
            out: http::response_head(status, "text/plain", &[], 0),
            sent: 0,
            file: None,
            at: 0,
            request,
        };
        self.since = now.0;
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "its inputs are separate things; a struct of them would serve this call alone"
    )]
    fn step(
        &mut self,
        server: u32,
        port: u16,
        net: &mut Net,
        storage: &dyn Storage,
        now: Instant,
        verdicts: &mut Vec<(Key, Verdict)>,
        events: &mut Vec<Event>,
    ) {
        match &self.phase {
            Phase::Listening => {
                // Connected (not while the handshake goes on).
                if !lost(net.socket(self.socket)) {
                    self.phase = Phase::Head(Vec::new());
                    self.since = now.0;
                }
            }
            Phase::Head(_) => self.read_head(port, net, now),
            Phase::Asking { .. } => self.asking(server, port, net, now, verdicts, events),
            Phase::Receiving { .. } => self.receive(port, net, storage, now, verdicts, events),
            Phase::Answer { request } => {
                let request = *request;
                match verdict(verdicts, Key::Request(request)) {
                    Some(Verdict::Drop) => self.again(net, port),
                    // The upload's last part refused (a full card, told in the
                    // step that told it whole): answered so.
                    Some(Verdict::Reject(status)) => {
                        self.refuse(u16::try_from(status).unwrap_or(503), now);
                    }
                    _ if Self::io(net.socket(self.socket), &mut self.secure).lost() => {
                        let _ = tell(events, Event::Gone { request });
                        self.again(net, port);
                    }
                    // Core answers within its `ANSWER_MS`, or closes it; one
                    // it forgot (an answer it could not hand over) is not
                    // kept waiting for ever.
                    _ if now.0 > self.since + ANSWER_MS => {
                        let _ = tell(events, Event::Gone { request });
                        self.refuse(503, now);
                    }
                    _ => {}
                }
            }
            Phase::Sending { .. } => self.send(port, net, storage, now.0, events),
            Phase::Closing => self.close(port, net, now.0),
        }
    }

    /// Reads the request's head; once it is whole, core is asked.
    fn read_head(&mut self, port: u16, net: &mut Net, now: Instant) {
        let mut io = Self::io(net.socket(self.socket), &mut self.secure);
        let Phase::Head(head) = &mut self.phase else {
            return;
        };
        while io.can_recv() && head.len() < http::MAX_REQUEST_HEAD {
            let room = http::MAX_REQUEST_HEAD - head.len();
            if head.try_reserve(room.min(1024)).is_err() {
                break;
            }
            let got = io.recv(|data| {
                let n = data.len().min(room).min(head.capacity() - head.len());
                head.extend_from_slice(&data[..n]);
                n
            });
            if got == 0 {
                break;
            }
        }
        // On a secure server this counts the wait for a TLS session and the
        // handshake too.
        match http::parse_request(head) {
            Ok(None) if io.lost() || now.0 > self.since + HEAD_MS => self.again(net, port),
            Ok(None) => {}
            Err(_) => self.refuse(400, now),
            // A chunked upload is not decoded: refused at the head, before
            // core is asked and before any body is taken.
            Ok(Some((request, _))) if request.chunked => self.refuse(411, now),
            Ok(Some((request, used))) => {
                let first = head.split_off(used);
                let head_len = used as u32;
                self.phase = Phase::Asking {
                    head: Head {
                        method: request.method,
                        target: request.target,
                        length: request.length,
                        chunked: request.chunked,
                        head_len,
                    },
                    first,
                    told: false,
                    ask_at: 0,
                };
                self.since = now.0;
            }
        }
    }

    /// Tells core of the head (once, and again when it said wait), and acts
    /// on what it decided.
    fn asking(
        &mut self,
        server: u32,
        port: u16,
        net: &mut Net,
        now: Instant,
        verdicts: &mut Vec<(Key, Verdict)>,
        events: &mut Vec<Event>,
    ) {
        match verdict(verdicts, Key::Conn(self.id)) {
            Some(Verdict::Accept { request, path }) => {
                let Phase::Asking { head, first, .. } =
                    core::mem::replace(&mut self.phase, Phase::Closing)
                else {
                    return;
                };
                self.since = now.0;
                self.accepted(request, path, head.length, first, now, events);
            }
            Some(Verdict::Reject(status)) => self.refuse(u16::try_from(status).unwrap_or(503), now),
            Some(Verdict::Busy) => {
                if let Phase::Asking { told, ask_at, .. } = &mut self.phase {
                    *told = false;
                    *ask_at = now.0 + ASK_AGAIN_MS;
                }
            }
            Some(Verdict::Drop) => self.again(net, port),
            None => {}
        }
        let Phase::Asking {
            head, told, ask_at, ..
        } = &mut self.phase
        else {
            return;
        };
        if *told {
            if Self::io(net.socket(self.socket), &mut self.secure).lost() {
                // The client left while core decided.
                self.again(net, port);
            }
            return;
        }
        if now.0 < *ask_at {
            return;
        }
        let (Some(method), Some(target)) = (own(&head.method), own(&head.target)) else {
            self.refuse(503, now);
            return;
        };
        let copy = Head {
            method,
            target,
            length: head.length,
            chunked: head.chunked,
            head_len: head.head_len,
        };
        if tell(
            events,
            Event::Head {
                server,
                conn: self.id,
                head: copy,
            },
        ) {
            *told = true;
        }
    }

    /// Core accepted the request: its body goes to `path`.
    fn accepted(
        &mut self,
        request: u32,
        path: String,
        length: u64,
        mut first: Vec<u8>,
        now: Instant,
        events: &mut Vec<Event>,
    ) {
        if length == 0 {
            let _ = tell(events, Event::Whole { request, total: 0 });
            self.phase = Phase::Answer { request };
            return;
        }
        // What came with the head is the body's start.
        first.truncate(
            first
                .len()
                .min(usize::try_from(length).unwrap_or(usize::MAX)),
        );
        let received = first.len() as u64;
        self.phase = Phase::Receiving {
            request,
            path,
            left: length - received,
            received: 0,
            part: first,
        };
        self.since = now.0;
    }

    /// Takes the body, appending it to its file in parts of [`PART`] bytes:
    /// fewer, larger writes to the card.
    fn receive(
        &mut self,
        port: u16,
        net: &mut Net,
        storage: &dyn Storage,
        now: Instant,
        verdicts: &mut Vec<(Key, Verdict)>,
        events: &mut Vec<Event>,
    ) {
        let ms = now.0;
        let mut io = Self::io(net.socket(self.socket), &mut self.secure);
        let Phase::Receiving {
            request,
            path,
            left,
            received,
            part,
        } = &mut self.phase
        else {
            return;
        };
        let request = *request;
        // Core ended it (a limit, the card's reserve, a stop): drop or answer.
        match verdict(verdicts, Key::Request(request)) {
            Some(Verdict::Reject(status)) => {
                self.refuse(u16::try_from(status).unwrap_or(503), now);
                return;
            }
            Some(Verdict::Drop) => {
                self.again(net, port);
                return;
            }
            _ => {}
        }
        let mut failed = false;
        loop {
            // A whole part (or the last one) is appended and told.
            if part.len() >= PART || (*left == 0 && !part.is_empty()) {
                let added = part.len() as u64;
                if storage.append(path, part).is_err() {
                    failed = true;
                    break;
                }
                part.clear();
                *received += added;
                self.since = ms;
                let body = Event::Body {
                    request,
                    received: *received,
                    added,
                };
                if !tell(events, body) {
                    failed = true;
                    break;
                }
                continue;
            }
            if *left == 0 || !io.can_recv() {
                break;
            }
            let want = (*left).min((PART - part.len()) as u64) as usize;
            if part.capacity() < PART && part.try_reserve_exact(PART - part.len()).is_err() {
                failed = true;
                break;
            }
            let got = io.recv(|data| {
                let n = data.len().min(want);
                part.extend_from_slice(&data[..n]);
                n
            });
            match got {
                0 => break,
                n => *left -= n as u64,
            }
        }
        if failed {
            // The card (or memory) failed: answered, and core is told.
            let _ = tell(events, Event::Gone { request });
            self.refuse(507, now);
        } else if *left == 0 {
            let total = *received;
            let _ = tell(events, Event::Whole { request, total });
            self.phase = Phase::Answer { request };
        } else if io.lost() || ms > self.since + STALL_MS {
            let _ = tell(events, Event::Gone { request });
            self.again(net, port);
        }
    }

    /// Sends the answer's head (and body), then the file, if any; closes once
    /// all went, and tells core the request is over.
    fn send(
        &mut self,
        port: u16,
        net: &mut Net,
        storage: &dyn Storage,
        ms: u64,
        events: &mut Vec<Event>,
    ) {
        let mut io = Self::io(net.socket(self.socket), &mut self.secure);
        io.drop_received();
        let Phase::Sending {
            out,
            sent,
            file,
            at,
            request,
        } = &mut self.phase
        else {
            return;
        };
        let mut ended = false;
        while *sent < out.len() && io.can_send() {
            match io.send_slice(&out[*sent..]) {
                n if n > 0 => {
                    if part_done(*sent as u64, (*sent + n) as u64) {
                        self.since = ms;
                    }
                    *sent += n;
                }
                _ => break,
            }
        }
        if *sent == out.len() {
            if out.capacity() > 0 {
                // Sent: its memory is not needed while a file goes.
                *out = Vec::new();
                *sent = 0;
            }
            match file {
                Some(f) if *at < f.size => {
                    ended = !send_file(&mut io, storage, f, at, &mut self.since, ms);
                }
                _ => {
                    io.close();
                    if let Some(request) = request.take() {
                        let _ = tell(events, Event::Gone { request });
                    }
                    self.phase = Phase::Closing;
                    self.since = ms;
                    return;
                }
            }
        }
        if ended || io.lost() || ms > self.since + STALL_MS {
            if let Some(request) = request.take() {
                let _ = tell(events, Event::Gone { request });
            }
            self.again(net, port);
        }
    }

    /// Closed once all was sent; the other side closes too (or it is given up
    /// on, a while after it has everything).
    fn close(&mut self, port: u16, net: &mut Net, ms: u64) {
        let mut io = Self::io(net.socket(self.socket), &mut self.secure);
        io.drop_received();
        if io.send_queue() > 0 {
            // Still going out: progress keeps it waiting.
            if ms > self.since + STALL_MS {
                self.again(net, port);
            }
            return;
        }
        if matches!(io.socket.state(), tcp::State::Closed | tcp::State::TimeWait)
            || ms > self.since + CLOSE_MS
        {
            self.again(net, port);
        }
    }
}

/// As much of `file` from `at` on as the socket takes, `since` set when a part
/// of it went; `false` where the file is gone or shorter than it was (the
/// connection ends early).
fn send_file(
    io: &mut Io<'_, '_>,
    storage: &dyn Storage,
    file: &File,
    at: &mut u64,
    since: &mut u64,
    ms: u64,
) -> bool {
    while *at < file.size && io.can_send() {
        let want = (file.size - *at).min(usize::MAX as u64) as usize;
        let read = io.send_with(|room| {
            let room_len = room.len().min(want);
            storage.read_at(&file.path, *at, &mut room[..room_len]).ok()
        });
        match read {
            Some(n) if n > 0 => {
                if part_done(*at, *at + n as u64) {
                    *since = ms;
                }
                *at += n as u64;
            }
            _ => return false,
        }
    }
    true
}

/// The address of the device.
pub type Ipv4 = smoltcp::wire::Ipv4Address;

/// `ip:port` as a plugin is shown it.
pub fn address_text(ip: Ipv4, port: u16) -> String {
    format!("{ip}:{port}")
}
