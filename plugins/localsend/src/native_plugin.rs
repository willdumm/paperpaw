//! The interface-7 LocalSend receiver. While its screen is open the reader
//! serves LocalSend's API on port 53317 (`core.net` `serve`, plain HTTP) and
//! announces itself every few seconds (`core.sockets` `broadcast` to the
//! port: the apps listen there for their multicast group, and a broadcast
//! reaches the same socket). A sender that hears it registers over HTTP and
//! lists the reader. Its offer is shown with Accept and Decline, and its
//! request waits for the answer (the host ends it at 120 s). Books go into
//! the library (`core.library` import); any other file goes to `Received/`
//! on the card. Closing the screen ends the serving.
use crate::{
    declarations::{BROADCAST, OPEN_TOKEN, SCREEN, SERVED_REQUEST, SERVER_EVENT},
    formats,
    protocol::{self, Me, Offer, Phase, Route, Session},
};
use alloc::{string::String, vec::Vec};
use paperpaw_sdk::{
    Handled,
    native::{
        Error, Host, Plugin,
        callbacks::{DrawFrame, Input},
        commands::{CommandSender, RedrawMode},
        device::{Device, WifiState},
        events::{Event, Incoming, kinds},
        files::Files,
        formatting::Arg,
        library::{Existing, Import, Library},
        net::{
            FileRoot, MAX_SERVED_BODY, Net, REQUEST_INPUT, Reason, Response, ServedRequest, Server,
            ServerState,
        },
        registrations,
        reply::Reply,
        secrets::{Secrets, wipe},
        sockets::{Broadcast, BroadcastKind, Reason as SockReason, SocketId, Sockets},
        storage::{self, Root},
        ui::{Instance, Open},
    },
};
use paperpaw_ui_kit::{
    Footer, Item, ItemList, ItemStep, Messages, Screens,
    files::{read_all, replace},
    mem::{SERVICE_BUFFER, buffer},
    read_event,
    text::{copy, format},
};

mod image {
    include!(concat!(env!("OUT_DIR"), "/localsend_declarations.rs"));
}

/// The plugin's number for its server.
const SERVER: u32 = 1;
/// What `serve` and `stop_serving` reply with, at most.
const SERVE_OUT: usize = 1536;
/// The room for `sec_random`'s reply (`secrets.md` 2.5).
const RANDOM_REPLY: usize = 1280;
/// How long one announcement collects answers before the next is sent.
const ANNOUNCE_MS: u32 = 5000;
/// Where an accepted session's answer is written when it is too long to send
/// inline.
const ACCEPTED_FILE: &str = "accepted.json";
/// The card folder for what is not a book.
const RECEIVED: &str = "Received";
/// The list's rows while an offer is asked.
const ACCEPT_ROW: usize = 0;
const DECLINE_ROW: usize = 1;

/// What the screen shows.
#[derive(Debug, Default)]
enum View {
    #[default]
    Starting,
    /// Serving at `address`.
    Ready,
    /// Not serving: the title and the words.
    Failed(&'static str, String),
}

/// One file that came, and where it went.
#[derive(Debug)]
struct Kept {
    name: String,
    /// `true` for the library, `false` for `Received/`.
    book: bool,
}

/// The open screen.
#[derive(Debug)]
struct Page {
    view: View,
    list: ItemList,
    started: bool,
    /// What came while the screen was open, newest first.
    kept: Vec<Kept>,
}

/// The plugin.
#[derive(Debug, Default)]
pub struct NativeLocalSend {
    screens: Screens<Page>,
    net: Option<Net>,
    sockets: Option<Sockets>,
    secrets: Option<Secrets>,
    files: Option<Files>,
    library: Option<Library>,
    device: Option<Device>,
    /// The name and fingerprint said to senders, made at the first serving.
    alias: String,
    fingerprint: String,
    /// It serves HTTPS (LocalSend's "encryption"), where the device can; the
    /// fingerprint is then the certificate's SHA-256.
    secure: bool,
    /// The address served at (`192.168.1.20:53317`), and its port.
    address: String,
    port: u16,
    /// The announcement under way.
    announcing: Option<SocketId>,
    phase: Phase,
}

/// The handle in `slot`, opened on first use.
fn handle<T>(slot: &mut Option<T>, open: impl FnOnce() -> Result<T, Error>) -> Result<&T, Error> {
    if slot.is_none() {
        *slot = Some(open()?);
    }
    slot.as_ref().ok_or(Error::State)
}

impl Plugin for NativeLocalSend {
    fn make(host: &Host<'_>) -> Result<Self, Error> {
        for batch in image::SCREENS
            .iter()
            .chain(image::NAVIGATION)
            .chain(image::EVENTS)
        {
            registrations::submit(host, batch)?;
        }
        Ok(Self::default())
    }

    fn event(
        &mut self,
        host: &Host<'_>,
        token: u32,
        incoming: Incoming<'_>,
        _: &mut Reply<'_>,
    ) -> Result<(), Error> {
        let Some(event) = read_event!(
            incoming;
            kinds::ActionRun,
            kinds::Server,
            kinds::ServedRequest,
            kinds::Broadcast,
            kinds::ScreenOpened,
            kinds::ScreenShown,
            kinds::ScreenClosed
        ) else {
            return Ok(());
        };
        match event {
            Event::ActionRun {
                action: "localsend.open",
                ..
            } if token == OPEN_TOKEN => {
                let mut scratch = [0; 128];
                CommandSender::new(host, &mut scratch).open(Open::screen("localsend.screen")?)
            }
            Event::ScreenOpened { instance, .. } if token == SCREEN => self.screens.open(
                instance,
                Page {
                    view: View::Starting,
                    list: ItemList::new(Vec::new()),
                    started: false,
                    kept: Vec::new(),
                },
            ),
            Event::ScreenShown {
                instance: Some(instance),
                ..
            } if token == SCREEN => {
                self.screens.shown(token, instance)?;
                self.begin(host)
            }
            Event::ScreenClosed { instance, .. } if token == SCREEN => self.end(host, instance),
            Event::Server(event) if token == SERVER_EVENT && event.server() == SERVER => {
                self.on_server(host, event.state())
            }
            Event::ServedRequest(request)
                if token == SERVED_REQUEST && request.server() == SERVER =>
            {
                self.on_request(host, &request)
            }
            Event::Broadcast(event) if token == BROADCAST => {
                if self.announcing != Some(event.id()) {
                    return Ok(());
                }
                match event.kind() {
                    BroadcastKind::Done if event.reason() == SockReason::None => {
                        self.announcing = None;
                        self.announce(host)
                    }
                    BroadcastKind::Done | BroadcastKind::Failed => {
                        self.announcing = None;
                        Ok(())
                    }
                    // Answers by UDP go to the apps' group, not here.
                    _ => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    fn draw(&mut self, host: &Host<'_>, token: u32, mut frame: DrawFrame<'_>) -> Result<(), Error> {
        let mut messages = Messages::new()?;
        let note = self.note(host, &mut messages)?;
        let page = self.screens.top(token).ok_or(Error::State)?;
        match &page.view {
            View::Ready => page.list.draw_with(
                host,
                &mut frame,
                "localsend.title",
                true,
                Footer::Note(&note),
            ),
            View::Starting => {
                let title = messages.copy(host, "localsend.starting")?;
                page.list.draw_with(
                    host,
                    &mut frame,
                    "localsend.title",
                    true,
                    Footer::Empty {
                        title: &title,
                        text: "",
                    },
                )
            }
            View::Failed(title, words) => {
                let title = messages.copy(host, title)?;
                page.list.draw_with(
                    host,
                    &mut frame,
                    "localsend.title",
                    true,
                    Footer::Empty {
                        title: &title,
                        text: words,
                    },
                )
            }
        }
    }

    fn input(&mut self, host: &Host<'_>, token: u32, input: Input<'_>) -> Result<Handled, Error> {
        let Some(page) = self.screens.top(token) else {
            return Ok(Handled::No);
        };
        let step = page.list.input(host, &input)?;
        if let ItemStep::Chosen(row) = step
            && matches!(self.phase, Phase::Asking { .. })
        {
            match row {
                ACCEPT_ROW => self.accept(host)?,
                DECLINE_ROW => self.decline(host)?,
                _ => {}
            }
        }
        Ok(ItemList::handled(step))
    }
}

impl NativeLocalSend {
    /// The screen shows the first time: the server is asked for.
    fn begin(&mut self, host: &Host<'_>) -> Result<(), Error> {
        let Some(page) = self.screens.top(SCREEN) else {
            return Ok(());
        };
        if page.started {
            return Ok(());
        }
        page.started = true;
        if self.fingerprint.is_empty() {
            match self.random_hex(host, 16) {
                Ok(fingerprint) => self.fingerprint = fingerprint,
                Err(Error::NoMemory) => return Err(Error::NoMemory),
                Err(_) => return self.fail(host, "localsend.failed", "localsend.no-random"),
            }
        }
        let server = Server::new(SERVER, protocol::PORT)?.max_body(MAX_SERVED_BODY)?;
        let (mut input, mut out) = (buffer(64)?, buffer(SERVE_OUT)?);
        let net = handle(&mut self.net, || Net::open(host))?;
        // HTTPS where the device serves it (the senders' default: their
        // "encryption"), else plain HTTP.
        self.secure = true;
        let mut served = net.serve(host, &server.secure(), &mut input, &mut out);
        if matches!(served, Err(Error::Unsupported)) {
            self.secure = false;
            served = net.serve(host, &server, &mut input, &mut out);
        }
        match served {
            Ok(()) => Ok(()),
            Err(Error::NoMemory) => Err(Error::NoMemory),
            Err(Error::Busy) => self.fail(host, "localsend.failed", "localsend.reason.busy"),
            Err(_) => self.fail(host, "localsend.failed", "localsend.reason.failed"),
        }
    }

    /// The screen closed: the server, the announcement and any session end.
    fn end(&mut self, host: &Host<'_>, instance: Instance) -> Result<(), Error> {
        self.screens.close(instance);
        self.phase = Phase::Idle;
        if let (Some(id), Some(sockets)) = (self.announcing.take(), &self.sockets) {
            let (mut input, mut out) = (buffer(64)?, buffer(256)?);
            // Ended with the screen anyway, but for memory.
            if let Err(Error::NoMemory) = sockets.close(host, id, &mut input, &mut out) {
                return Err(Error::NoMemory);
            }
        }
        if let Some(net) = &self.net {
            let (mut input, mut out) = (buffer(64)?, buffer(SERVE_OUT)?);
            if let Err(Error::NoMemory) = net.stop_serving(host, SERVER, &mut input, &mut out) {
                return Err(Error::NoMemory);
            }
        }
        match storage::remove(host, Root::Data, ACCEPTED_FILE) {
            Err(Error::NoMemory) => Err(Error::NoMemory),
            _ => Ok(()),
        }
    }

    fn on_server(&mut self, host: &Host<'_>, state: ServerState<'_>) -> Result<(), Error> {
        match state {
            ServerState::Started { address } => {
                self.address = copy(address)?;
                self.port = address
                    .rsplit_once(':')
                    .and_then(|(_, port)| port.parse().ok())
                    .unwrap_or(protocol::PORT);
                if self.secure {
                    self.identify(host)?;
                }
                self.alias = self.name(host)?;
                self.ready(host)?;
                self.announce(host)
            }
            ServerState::Failed { reason } | ServerState::Stopped { reason } => {
                if reason == Reason::Ok {
                    return Ok(());
                }
                self.phase = Phase::Idle;
                let key = match reason {
                    Reason::NoNetwork => "localsend.reason.no-network",
                    Reason::Offline => "localsend.reason.offline",
                    _ => "localsend.reason.failed",
                };
                self.fail(host, "localsend.stopped", key)
            }
            _ => Ok(()),
        }
    }

    /// Over HTTPS the fingerprint is the certificate's SHA-256 (protocol
    /// v2.2); where the host cannot tell it, the random one stays.
    fn identify(&mut self, host: &Host<'_>) -> Result<(), Error> {
        let Some(net) = &self.net else {
            return Ok(());
        };
        let (mut input, mut out) = (buffer(64)?, buffer(SERVE_OUT)?);
        match net.identity(host, SERVER, &mut input, &mut out) {
            Ok(sha256) => {
                self.fingerprint = protocol::hex(&sha256)?;
                Ok(())
            }
            Err(Error::NoMemory) => Err(Error::NoMemory),
            Err(_) => Ok(()),
        }
    }

    /// The name senders show: the reader's name in the network, else
    /// "PaperPaw".
    fn name(&mut self, host: &Host<'_>) -> Result<String, Error> {
        let device = handle(&mut self.device, || Device::open(host))?;
        let (mut input, mut out) = (buffer(SERVICE_BUFFER)?, buffer(SERVICE_BUFFER)?);
        match device.wifi(host, &mut input, &mut out) {
            Ok(info)
                if matches!(info.state(), WifiState::Online | WifiState::Hosting)
                    && !info.host_name().is_empty() =>
            {
                copy(info.host_name())
            }
            Err(Error::NoMemory) => Err(Error::NoMemory),
            _ => copy("PaperPaw"),
        }
    }

    fn me(&self) -> Me<'_> {
        Me {
            alias: &self.alias,
            fingerprint: &self.fingerprint,
            port: self.port,
            https: self.secure,
        }
    }

    /// Sends one announcement; the next follows when it is done.
    fn announce(&mut self, host: &Host<'_>) -> Result<(), Error> {
        if self.announcing.is_some() || !self.serving() {
            return Ok(());
        }
        let said = protocol::me_json(&self.me(), Some(true))?;
        let sockets = handle(&mut self.sockets, || Sockets::open(host))?;
        let ports = [protocol::PORT];
        let (mut input, mut out) = (buffer(SERVICE_BUFFER)?, buffer(256)?);
        let started = Broadcast::new(BROADCAST, said.as_bytes(), ANNOUNCE_MS, &ports)
            .and_then(|announcement| sockets.broadcast(host, &announcement, &mut input, &mut out));
        match started {
            Ok(id) => {
                self.announcing = Some(id);
                Ok(())
            }
            Err(Error::NoMemory) => Err(Error::NoMemory),
            // Not heard: senders still find the reader by its address.
            Err(_) => Ok(()),
        }
    }

    fn serving(&mut self) -> bool {
        matches!(
            self.screens.top(SCREEN).map(|page| &page.view),
            Some(View::Ready)
        )
    }

    /// A request came. Whatever it asks, an answer is sent and the callback
    /// ends well: nothing a device on the network sends may fail the plugin.
    fn on_request(&mut self, host: &Host<'_>, request: &ServedRequest<'_>) -> Result<(), Error> {
        match self.answer(host, request) {
            Ok(()) => Ok(()),
            Err(error) => {
                let status = if error == Error::NoMemory { 503 } else { 500 };
                // Nothing more to do where even that is not sent, but for memory.
                if let Err(Error::NoMemory) = self.send(host, request.request(), status, b"") {
                    return Err(Error::NoMemory);
                }
                Ok(())
            }
        }
    }

    fn answer(&mut self, host: &Host<'_>, request: &ServedRequest<'_>) -> Result<(), Error> {
        let number = request.request();
        let body = match request.body_len() {
            Some(_) => Some(format(format_args!(
                ".received/{}/{}",
                request.server(),
                number
            ))?),
            None => None,
        };
        let now = request.now_ms();
        match protocol::route(request.method(), request.target())? {
            Route::Info | Route::Register => {
                let said = protocol::me_json(&self.me(), None)?;
                self.send_json(host, number, &said)
            }
            Route::Prepare => {
                let Some(body) = body else {
                    return self.send(host, number, 400, b"");
                };
                if self.phase.busy(now) {
                    return self.send(host, number, 409, b"");
                }
                let text = read_all(host, Root::Data, &body, protocol::MOST_OFFER_BYTES)?;
                let offer = match text.map(String::from_utf8) {
                    Some(Ok(text)) => protocol::offer(&text)?,
                    _ => None,
                };
                let Some(offer) = offer else {
                    return self.send(host, number, 400, b"");
                };
                self.ask(host, number, offer, now)
            }
            Route::Upload {
                session,
                file,
                token,
            } => match self.phase.check_upload(&session, &file, &token, now) {
                Err(status) => self.send(host, number, status, b""),
                Ok(index) => match body {
                    Some(body) => self.take(host, number, index, &body),
                    None => self.send(host, number, 400, b""),
                },
            },
            Route::UploadMissing => self.send(host, number, 400, b""),
            Route::Cancel { session } => {
                let asked = match &self.phase {
                    Phase::Asking { request, .. } => Some(*request),
                    _ => None,
                };
                if !self.phase.cancel(&session) {
                    return self.send(host, number, 403, b"");
                }
                if let Some(asked) = asked {
                    self.send(host, asked, 403, b"")?;
                }
                self.ready(host)?;
                self.send(host, number, 200, b"")
            }
            Route::Unknown => self.send(host, number, 404, b""),
        }
    }

    /// Holds the offer's request and asks the user.
    fn ask(&mut self, host: &Host<'_>, request: u32, offer: Offer, now: u64) -> Result<(), Error> {
        self.phase = Phase::Asking {
            request,
            offer,
            since_ms: now,
        };
        self.ready(host)
    }

    /// The user accepted: the session gets its id and tokens and the sender
    /// its answer.
    fn accept(&mut self, host: &Host<'_>) -> Result<(), Error> {
        let Phase::Asking {
            request,
            offer,
            since_ms,
        } = core::mem::take(&mut self.phase)
        else {
            return Ok(());
        };
        let id = self.random_hex(host, 16)?;
        let mut tokens = Vec::new();
        tokens
            .try_reserve_exact(offer.files.len())
            .map_err(|_| Error::NoMemory)?;
        for _ in &offer.files {
            tokens.push(self.random_hex(host, 16)?);
        }
        let session = Session::new(id, offer, tokens, since_ms);
        let said = session.accepted_json()?;
        self.phase = Phase::Receiving(session);
        self.send_json(host, request, &said)?;
        self.ready(host)
    }

    fn decline(&mut self, host: &Host<'_>) -> Result<(), Error> {
        if let Phase::Asking { request, .. } = core::mem::take(&mut self.phase) {
            self.send(host, request, 403, b"")?;
        }
        self.ready(host)
    }

    /// File `index` of the session came as `body`: it is kept, and the
    /// sender told.
    fn take(
        &mut self,
        host: &Host<'_>,
        number: u32,
        index: usize,
        body: &str,
    ) -> Result<(), Error> {
        let Phase::Receiving(session) = &mut self.phase else {
            return self.send(host, number, 409, b"");
        };
        let name = copy(&session.files[index].file.name)?;
        let kept = self.keep(host, body, &name);
        let book = match kept {
            Ok(book) => book,
            Err(Error::NoMemory) => return Err(Error::NoMemory),
            Err(Error::Full | Error::NoSpace) => return self.send(host, number, 507, b""),
            Err(_) => return self.send(host, number, 500, b""),
        };
        if let Phase::Receiving(session) = &mut self.phase {
            session.files[index].done = true;
            if session.complete() {
                self.phase = Phase::Idle;
            }
        }
        if let Some(page) = self.screens.top(SCREEN) {
            page.kept.try_reserve(1).map_err(|_| Error::NoMemory)?;
            page.kept.insert(0, Kept { name, book });
        }
        self.send(host, number, 200, b"")?;
        self.ready(host)
    }

    /// Puts the received `body` on the card as `name`: a book into the
    /// library, anything else into `Received/`, never over a file there.
    /// Whether it was a book.
    fn keep(&mut self, host: &Host<'_>, body: &str, name: &str) -> Result<bool, Error> {
        // The library's import takes any file: books are told by the
        // extensions the formats read.
        let book = formats::is_book(name, &formats::book_extensions(host)?);
        let library = match handle(&mut self.library, || Library::open(host)) {
            Ok(library) if book => Some(library),
            Err(Error::NoMemory) => return Err(Error::NoMemory),
            _ => None,
        };
        if let Some(library) = library {
            let (mut input, mut out) = (buffer(SERVICE_BUFFER)?, buffer(SERVICE_BUFFER)?);
            let import = Import::new(body, name).existing(Existing::FreeName);
            match library.import(host, &import, &mut input, &mut out) {
                Ok(_) => return Ok(true),
                // A name the card refuses in the library folder: a file then.
                Err(Error::Invalid) => {}
                Err(error) => return Err(error),
            }
        }
        let files = handle(&mut self.files, || Files::open(host))?;
        let (mut input, mut out) = (
            buffer(paperpaw_sdk::native::files::INPUT_BYTES)?,
            buffer(paperpaw_sdk::native::files::OUTPUT_BYTES)?,
        );
        match files.make_dir(host, Root::Files, RECEIVED, &mut input, &mut out) {
            Ok(()) => {}
            Err(error) => return Err(error),
        }
        let (stem, extension) = match name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
            _ => (name, None),
        };
        for n in 1..100u32 {
            let path = match (n, extension) {
                (1, _) => format(format_args!("{RECEIVED}/{name}"))?,
                (_, Some(extension)) => {
                    format(format_args!("{RECEIVED}/{stem} ({n}).{extension}"))?
                }
                (_, None) => format(format_args!("{RECEIVED}/{stem} ({n})"))?,
            };
            let moved = files.move_entry(
                host,
                Root::Data,
                body,
                Root::Files,
                &path,
                false,
                &mut input,
                &mut out,
            );
            match moved {
                Ok(()) => return Ok(false),
                Err(Error::State) => {}
                Err(error) => return Err(error),
            }
        }
        Err(Error::State)
    }

    /// The list and the screen for where the receiver stands now.
    fn ready(&mut self, host: &Host<'_>) -> Result<(), Error> {
        let mut messages = Messages::new()?;
        let mut rows = Vec::new();
        match &self.phase {
            Phase::Asking { offer, .. } => {
                rows.push(Item::row(&messages.copy(host, "localsend.accept")?, "")?);
                rows.push(Item::row(&messages.copy(host, "localsend.decline")?, "")?);
                for file in &offer.files {
                    rows.push(Item::row(&file.name, &size(file.size)?)?);
                }
            }
            Phase::Receiving(session) => {
                let (got, waiting) = (
                    messages.copy(host, "localsend.got")?,
                    messages.copy(host, "localsend.waiting")?,
                );
                for file in &session.files {
                    let state = if file.done { &got } else { &waiting };
                    rows.push(Item::row(&file.file.name, state)?);
                }
            }
            Phase::Idle => {
                rows.push(Item::row(
                    &messages.copy(host, "localsend.name")?,
                    &self.alias,
                )?);
                rows.push(Item::row(
                    &messages.copy(host, "localsend.address")?,
                    &self.address,
                )?);
            }
        }
        if let Some(page) = self.screens.top(SCREEN) {
            if !page.kept.is_empty() && !matches!(self.phase, Phase::Asking { .. }) {
                rows.push(Item::heading(&messages.copy(host, "localsend.kept")?)?);
                let (library, received) = (
                    messages.copy(host, "localsend.kept.library")?,
                    messages.copy(host, "localsend.kept.received")?,
                );
                for kept in &page.kept {
                    let place = if kept.book { &library } else { &received };
                    rows.push(Item::row(&kept.name, place)?);
                }
            }
            page.view = View::Ready;
            page.list.replace(rows);
        }
        redraw(host)
    }

    /// The note under the list: what to do, or the offer asked about.
    fn note(&self, host: &Host<'_>, messages: &mut Messages) -> Result<String, Error> {
        match &self.phase {
            Phase::Asking { offer, .. } => {
                let bytes = size(offer.bytes())?;
                let sender = if offer.sender.is_empty() {
                    "?"
                } else {
                    &offer.sender
                };
                messages.format(
                    host,
                    "localsend.offer",
                    &[
                        Arg::Text {
                            name: "sender",
                            value: sender,
                        },
                        Arg::Text {
                            name: "size",
                            value: &bytes,
                        },
                        Arg::Count(offer.files.len() as i64),
                    ],
                )
            }
            Phase::Receiving(session) => messages.format(
                host,
                "localsend.receiving",
                &[
                    Arg::Text {
                        name: "sender",
                        value: &session.sender,
                    },
                    Arg::Int {
                        name: "got",
                        value: session.received() as i64,
                    },
                    Arg::Count(session.files.len() as i64),
                ],
            ),
            Phase::Idle => messages.format(
                host,
                "localsend.hint",
                &[Arg::Text {
                    name: "name",
                    value: &self.alias,
                }],
            ),
        }
    }

    fn fail(&mut self, host: &Host<'_>, title: &'static str, reason: &str) -> Result<(), Error> {
        let words = Messages::new()?.copy(host, reason)?;
        if let Some(page) = self.screens.top(SCREEN) {
            page.view = View::Failed(title, words);
            page.list.replace(Vec::new());
        }
        redraw(host)
    }

    /// `bytes` random bytes from the device's source, as hex.
    fn random_hex(&mut self, host: &Host<'_>, bytes: usize) -> Result<String, Error> {
        let secrets = handle(&mut self.secrets, || Secrets::open(host))?;
        let (mut input, mut out) = (buffer(128)?, buffer(RANDOM_REPLY)?);
        let drawn = secrets
            .random(host, bytes, &mut input, &mut out)
            .and_then(|drawn| protocol::hex(drawn.bytes()));
        wipe(&mut out);
        drawn
    }

    /// Sends JSON: inline where it fits, else from a file of the data folder.
    fn send_json(&mut self, host: &Host<'_>, number: u32, json: &str) -> Result<(), Error> {
        let mut response = Response::new(number, 200)?.content_type("application/json")?;
        if json.len() <= paperpaw_sdk::native::net::MAX_RESPONSE_BODY {
            response = response.body(json.as_bytes())?;
        } else {
            replace(host, Root::Data, ACCEPTED_FILE, json.as_bytes())?;
            response = response.send_file(FileRoot::Data, ACCEPTED_FILE)?;
        }
        self.respond(host, &response)
    }

    fn send(
        &mut self,
        host: &Host<'_>,
        number: u32,
        status: u16,
        body: &[u8],
    ) -> Result<(), Error> {
        let response = Response::new(number, status)?
            .content_type("text/plain; charset=utf-8")?
            .body(body)?;
        self.respond(host, &response)
    }

    fn respond(&mut self, host: &Host<'_>, response: &Response<'_>) -> Result<(), Error> {
        let (mut input, mut out) = (buffer(REQUEST_INPUT)?, buffer(SERVE_OUT)?);
        let net = handle(&mut self.net, || Net::open(host))?;
        match net.respond(host, response, &mut input, &mut out) {
            // Ended already (the sender went, or the 120 s passed).
            Ok(()) | Err(Error::NotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// `bytes` for a person: B, KB or MB.
fn size(bytes: u64) -> Result<String, Error> {
    if bytes < 1024 {
        format(format_args!("{bytes} B"))
    } else if bytes < 1024 * 1024 {
        format(format_args!("{} KB", bytes.div_ceil(1024)))
    } else {
        format(format_args!(
            "{}.{} MB",
            bytes / (1024 * 1024),
            bytes % (1024 * 1024) * 10 / (1024 * 1024)
        ))
    }
}

fn redraw(host: &Host<'_>) -> Result<(), Error> {
    let mut scratch = [0; 64];
    CommandSender::new(host, &mut scratch).queue_redraw(RedrawMode::Partial)
}

#[cfg(test)]
mod tests {
    use super::size;

    #[test]
    fn sizes_are_said_shortly() {
        assert_eq!(size(10).unwrap(), "10 B");
        assert_eq!(size(1025).unwrap(), "2 KB");
        assert_eq!(size(5 * 1024 * 1024 + 512 * 1024).unwrap(), "5.5 MB");
    }
}
