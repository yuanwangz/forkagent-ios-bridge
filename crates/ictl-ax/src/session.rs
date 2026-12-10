//! A remoteAXService session: the handshake Xcode 27's Device Hub does, the trees the phone pushes after every
//! change, and requests (one at a time).
//!
//! The handshake matters: the phone asks the host `hostAPIVersion` and wants every message acknowledged. A host
//! that doesn't answer still gets a first tree but no more pushes once WebDriverAgent isn't running (our rounds 1
//! and 2, `docs/dev/ios27-native.md`). Answering as Xcode does (7), acknowledging, and waiting for
//! `deviceAPIVersion` before `clientNeedsAccessibility:` keeps it answering without WDA (round 3).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use plist::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, oneshot, watch};

use crate::archive::{self, Obj, ObjectRef, Param};
use crate::dtx::{self, Frame};
use crate::tree::{self, Element, Pushed, attr};
use crate::{AxError, Result};

/// What Xcode 27's AXAuditRemoteDevice answers when the phone asks `hostAPIVersion`
const HOST_API_VERSION: u64 = 7;
/// The cached-tree client type Xcode uses
const CLIENT_TYPE: i64 = 2;
/// One request's answer takes 5–60 ms over USB
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Request types: the cases of `-[AXPTranslator processTranslatorRequest:]`
pub mod request {
    /// An application's element by process (parameter `pid`)
    pub const APP_OBJECT: i64 = 1;
    /// Reverse-engineered `remoteAXService` protocol index: single-attribute request (kept intentionally as protocol documentation)
    pub const ATTRIBUTE: i64 = 2;
    pub const FRONTMOST_APP: i64 = 4;
    /// Several attributes (parameter `attributes`)
    pub const ATTRIBUTES: i64 = 5;
    pub const TREE_DUMP: i64 = 11;
}

/// An `AXPTranslatorResponse`
#[derive(Debug, Clone)]
pub struct Response {
    pub request_type: i64,
    pub notification: i64,
    pub error: i64,
    pub object: Option<ObjectRef>,
    pub result: Obj,
}

impl Response {
    fn from_obj(o: &Obj) -> Option<Self> {
        if o.class() != Some("AXPTranslatorResponse") {
            return None;
        }
        let int = |k| o.field(k).and_then(Obj::as_int).unwrap_or(0) as i64;
        Some(Self {
            request_type: int("associatedRequestType"),
            notification: int("notification"),
            error: int("error"),
            object: o.field("associatedTranslationObject").and_then(tree::object_ref),
            result: o.field("resultData").cloned().unwrap_or(Obj::Null),
        })
    }
}

/// Why [`Session::walk_report`] stopped before visiting the whole tree
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkCutoff {
    /// Reached the element count limit
    ElementLimit,
    /// Reached the time budget
    Timeout,
    /// Reached the max nesting depth
    DepthLimit,
    /// One or more live elements could not be read
    Unreadable,
}

/// Which phase of a `remoteAXService` operation hit its timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutPhase {
    /// Waiting to acquire the session's exclusive request lock (`Session::requests`).
    Lock,
    /// Caller's time budget had already elapsed before the request was sent.
    Budget,
    /// Writing the request frame(s) onto the stream did not complete in time.
    Write,
    /// Waiting for the matching reply frame(s) from the phone timed out.
    Reply,
}

impl std::fmt::Display for TimeoutPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Lock => "lock",
            Self::Budget => "budget",
            Self::Write => "write",
            Self::Reply => "reply",
        })
    }
}

/// Which `remoteAXService` operation timed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutOp {
    /// Initial DTX handshake (`deviceAPIVersion`).
    DeviceApiVersion,
    /// `FRONTMOST_APP` (request type 4).
    FrontmostApp,
    /// `APP_OBJECT` (request type 1).
    AppObject,
    /// `ATTRIBUTES` (request type 5, single or pipelined batch).
    Attributes,
    /// `ATTRIBUTE` (request type 2).
    Attribute,
    /// `TREE_DUMP` (request type 11).
    TreeDump,
    /// Any other numeric `AXPTranslatorRequest` type.
    Request(i64),
}

impl TimeoutOp {
    pub fn from_request_type(request_type: i64) -> Self {
        match request_type {
            request::APP_OBJECT => Self::AppObject,
            request::ATTRIBUTE => Self::Attribute,
            request::FRONTMOST_APP => Self::FrontmostApp,
            request::ATTRIBUTES => Self::Attributes,
            request::TREE_DUMP => Self::TreeDump,
            other => Self::Request(other),
        }
    }
}

impl std::fmt::Display for TimeoutOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceApiVersion => f.write_str("deviceAPIVersion"),
            Self::FrontmostApp => f.write_str("frontmost_app"),
            Self::AppObject => f.write_str("app_object"),
            Self::Attributes => f.write_str("attributes"),
            Self::Attribute => f.write_str("attribute"),
            Self::TreeDump => f.write_str("tree_dump"),
            Self::Request(n) => write!(f, "request({n})"),
        }
    }
}

/// Structured diagnostics for an [`AxError::Timeout`] or stalled-write I/O timeout (never carries screen text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeoutDetail {
    /// Which request or handshake step timed out.
    pub op: TimeoutOp,
    /// Which phase inside the call hit the timeout.
    pub phase: TimeoutPhase,
    /// How long this call or phase waited before timing out.
    pub waited: Duration,
    /// Time budget allowed for this call or phase.
    pub budget: Duration,
    /// Number of non-matching/late reply frames passed over before timing out.
    pub skipped_replies: usize,
    /// Age of this AX session when the timeout occurred.
    pub session_age: Duration,
    /// Time since the last DTX frame of any kind was received on this session (`None` if no frame was ever received).
    pub since_last_frame: Option<Duration>,
}

impl std::fmt::Display for TimeoutDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} [phase={}, waited={}ms/{}ms",
            self.op,
            self.phase,
            self.waited.as_millis(),
            self.budget.as_millis()
        )?;
        if self.skipped_replies > 0 {
            write!(f, ", skipped={}", self.skipped_replies)?;
        }
        write!(f, ", session={}ms", self.session_age.as_millis())?;
        match self.since_last_frame {
            Some(d) => write!(f, ", last_frame={}ms", d.as_millis())?,
            None => f.write_str(", last_frame=none")?,
        }
        f.write_str("]")
    }
}

/// A pushed tree and when it came
#[derive(Debug, Clone)]
pub struct PushedAt {
    pub tree: Pushed,
    pub at: Instant,
}

/// What the one caller at a time ([`Session::requests`]) waits for: the translator's responses to its requests, or
/// the DTX reply to one message of ours that asked for it (the farewell, [`Session::close_within`])
enum Waiting {
    Responses(mpsc::UnboundedSender<Response>),
    Reply(u32, oneshot::Sender<()>),
}

/// Where answers go while requests are out
type Waiter = Arc<Mutex<Option<Waiting>>>;
/// Attribute requests sent at once in a walk: answers carry the element they are for, so they need no waiting one by
/// one (a walk of 57 elements took 2.5 s one at a time over USB)
const BATCH: usize = 64;

pub struct Session<S> {
    writer: Arc<tokio::sync::Mutex<WriteHalf<S>>>,
    waiter: Waiter,
    pushes: watch::Receiver<Option<Arc<PushedAt>>>,
    closed: watch::Receiver<bool>,
    /// Monotonic timestamp when [`Session::connect`] started (used for [`TimeoutDetail::session_age`]).
    opened_at: Instant,
    /// `0` if no DTX frame has ever been received; otherwise `1 + nanos_since_opened` of the latest received frame.
    last_frame_nanos: Arc<AtomicU64>,
    /// A request stopped halfway (cancelled, or its write failed): what is on the stream is no longer known (half a
    /// message written, an answer still to come for nobody), so the session counts as closed and is opened again
    abandoned: AtomicBool,
    /// A write did not finish (cancelled, or failed): part of a message may be on the stream, so nothing more is
    /// written on it, not even the farewell. Stays set once set
    write_torn: Arc<AtomicBool>,
    /// Request types that previously timed out after being written onto the wire: a subsequent request of the same type
    /// cannot safely distinguish a late reply (especially an error or unkeyed reply), so reusing the session for that
    /// type abandons it and forces a clean reconnect.
    stale_request_types: Mutex<HashSet<i64>>,
    requests: tokio::sync::Mutex<()>,
    next_id: AtomicU32,
    reader: tokio::task::JoinHandle<()>,
}

impl<S> Drop for Session<S> {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// One request on the stream: unless [`InFlight::done`] is called, dropping it (the request was cancelled, or failed
/// writing) abandons the session ([`Session::is_closed`]). When a write was torn its reader stops too, as it would
/// otherwise go on answering the phone on a stream that may hold half a message; a request written whole leaves the
/// stream sound, so the reader goes on (late answers find nobody waiting) and the farewell can still be acknowledged.
/// The answer channel is let go either way
struct InFlight<'a> {
    abandoned: &'a AtomicBool,
    write_torn: &'a AtomicBool,
    waiter: &'a Waiter,
    reader: &'a tokio::task::JoinHandle<()>,
    done: bool,
}

impl InFlight<'_> {
    fn done(mut self) {
        self.done = true;
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.abandoned.store(true, Ordering::SeqCst);
            if self.write_torn.load(Ordering::SeqCst) {
                self.reader.abort();
            }
        }
        self.waiter.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}

/// Writing one request, at most this long: a stream that takes no more means the phone or the link stopped
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// A write that didn't finish in time: the link, not the service (an unanswered service is [`AxError::Timeout`],
/// which the daemon restarts it for).
fn write_stalled(detail: TimeoutDetail) -> AxError {
    AxError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("writing {detail}")))
}

fn record_frame(opened_at: Instant, last_frame_nanos: &AtomicU64) {
    let nanos = opened_at.elapsed().as_nanos().min((u64::MAX - 1) as u128) as u64;
    last_frame_nanos.store(nanos + 1, Ordering::Release);
}

fn since_last_frame_at(opened_at: Instant, last_frame_nanos: &AtomicU64, now: Instant) -> Option<Duration> {
    let raw = last_frame_nanos.load(Ordering::Acquire);
    if raw == 0 {
        return None;
    }
    let last = opened_at + Duration::from_nanos(raw - 1);
    Some(now.saturating_duration_since(last))
}

fn build_timeout_detail(
    opened_at: Instant,
    last_frame_nanos: &AtomicU64,
    op: TimeoutOp,
    phase: TimeoutPhase,
    started: Instant,
    budget: Duration,
    skipped_replies: usize,
) -> TimeoutDetail {
    let now = Instant::now();
    TimeoutDetail {
        op,
        phase,
        waited: now.saturating_duration_since(started),
        budget,
        skipped_replies,
        session_age: now.saturating_duration_since(opened_at),
        since_last_frame: since_last_frame_at(opened_at, last_frame_nanos, now),
    }
}

async fn send<W: AsyncWrite + Unpin>(w: &mut W, bytes: &[u8]) -> Result<()> {
    w.write_all(bytes).await?;
    w.flush().await?;
    Ok(())
}

/// [`send`] on a session's stream: a write that does not finish (cancelled, or failed) sets `torn`
async fn send_whole<W: AsyncWrite + Unpin>(w: &mut W, torn: &AtomicBool, bytes: &[u8]) -> Result<()> {
    struct Unfinished<'a>(Option<&'a AtomicBool>);
    impl Drop for Unfinished<'_> {
        fn drop(&mut self) {
            if let Some(torn) = self.0 {
                torn.store(true, Ordering::SeqCst);
            }
        }
    }
    let mut unfinished = Unfinished(Some(torn));
    send(w, bytes).await?;
    unfinished.0 = None;
    Ok(())
}

/// The reply a message that wants one gets: `hostAPIVersion` is answered, anything else acknowledged
fn answer(frame: &Frame, selector: Option<&str>) -> Option<Vec<u8>> {
    if !frame.expects_reply {
        return None;
    }
    let value = (selector == Some("hostAPIVersion")).then(|| Value::Integer(HOST_API_VERSION.into()));
    Some(dtx::reply(frame, value))
}

struct PendingEntry<T> {
    object: ObjectRef,
    meta: T,
}

/// O(1) pending-request map keyed by `(pid, id)` with FIFO fallback when a response omits its object
struct PendingMap<T> {
    by_id: HashMap<(i64, u64), PendingEntry<T>>,
    order: VecDeque<(i64, u64)>,
}

impl<T> PendingMap<T> {
    fn new() -> Self {
        Self { by_id: HashMap::new(), order: VecDeque::new() }
    }

    fn len(&self) -> usize {
        self.by_id.len()
    }

    fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    fn contains(&self, object: ObjectRef) -> bool {
        self.by_id.contains_key(&(object.pid, object.id))
    }

    fn insert(&mut self, object: ObjectRef, meta: T) {
        let key = (object.pid, object.id);
        if self.by_id.insert(key, PendingEntry { object, meta }).is_none() {
            self.order.push_back(key);
        }
    }

    fn take(&mut self, object: Option<ObjectRef>) -> Option<PendingEntry<T>> {
        if let Some(a) = object {
            return self.by_id.remove(&(a.pid, a.id));
        }
        // Without an object on the response, match the oldest still waiting (answers come in order)
        while let Some(key) = self.order.pop_front() {
            if let Some(entry) = self.by_id.remove(&key) {
                return Some(entry);
            }
        }
        None
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Session<S> {
    /// Handshake on a fresh connection to the service, within `wait`
    pub async fn connect(stream: S, wait: Duration) -> Result<Self> {
        let opened_at = Instant::now();
        let deadline = tokio::time::Instant::now() + wait;
        let last_frame_nanos = Arc::new(AtomicU64::new(0));
        let make_hs_detail = |phase: TimeoutPhase| {
            build_timeout_detail(opened_at, &last_frame_nanos, TimeoutOp::DeviceApiVersion, phase, opened_at, wait, 0)
        };
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::with_capacity(64 * 1024, reader);
        let capabilities = archive::encode_int_dict(&[
            ("com.apple.private.DTXBlockCompression", 0),
            ("com.apple.private.DTXConnection", 1),
        ]);
        let cap_msg = dtx::invocation(1, "_notifyOfPublishedCapabilities:", vec![capabilities], false);
        tokio::time::timeout_at(deadline, send(&mut writer, &cap_msg))
            .await
            .map_err(|_| write_stalled(make_hs_detail(TimeoutPhase::Write)))??;
        let ver_msg = dtx::invocation(2, "deviceAPIVersion", Vec::new(), true);
        tokio::time::timeout_at(deadline, send(&mut writer, &ver_msg))
            .await
            .map_err(|_| write_stalled(make_hs_detail(TimeoutPhase::Write)))??;
        loop {
            let f = tokio::time::timeout_at(deadline, dtx::read_frame(&mut reader))
                .await
                .map_err(|_| AxError::Timeout(make_hs_detail(TimeoutPhase::Reply)))??;
            record_frame(opened_at, &last_frame_nanos);
            let sel = f.expects_reply.then(|| f.selector()).flatten();
            if let Some(b) = answer(&f, sel.as_deref()) {
                tokio::time::timeout_at(deadline, send(&mut writer, &b))
                    .await
                    .map_err(|_| write_stalled(make_hs_detail(TimeoutPhase::Write)))??;
            }
            if f.identifier == 2 && f.conversation % 2 == 1 {
                break;
            }
        }
        // The translator answers only a client that needs accessibility; it then pushes the screen's tree after
        // every change
        let yes = archive::encode_scalar(Value::Boolean(true));
        let need_msg = dtx::invocation(3, "clientNeedsAccessibility:", vec![yes], false);
        tokio::time::timeout_at(deadline, send(&mut writer, &need_msg))
            .await
            .map_err(|_| write_stalled(make_hs_detail(TimeoutPhase::Write)))??;

        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let waiter: Waiter = Arc::default();
        let write_torn = Arc::new(AtomicBool::new(false));
        let (push_tx, pushes) = watch::channel(None);
        let (closed_tx, closed) = watch::channel(false);
        let reader = tokio::spawn(read_loop(
            reader,
            writer.clone(),
            write_torn.clone(),
            waiter.clone(),
            push_tx,
            closed_tx,
            opened_at,
            last_frame_nanos.clone(),
        ));
        Ok(Self {
            writer,
            waiter,
            pushes,
            closed,
            opened_at,
            last_frame_nanos,
            abandoned: AtomicBool::new(false),
            write_torn,
            stale_request_types: Mutex::default(),
            requests: tokio::sync::Mutex::new(()),
            next_id: AtomicU32::new(4),
            reader,
        })
    }
}

// the session's shared state, handed over one by one
#[allow(clippy::too_many_arguments)]
async fn read_loop<S: AsyncRead + AsyncWrite + Unpin + Send>(
    mut reader: BufReader<ReadHalf<S>>,
    writer: Arc<tokio::sync::Mutex<WriteHalf<S>>>,
    write_torn: Arc<AtomicBool>,
    waiter: Waiter,
    pushes: watch::Sender<Option<Arc<PushedAt>>>,
    closed: watch::Sender<bool>,
    opened_at: Instant,
    last_frame_nanos: Arc<AtomicU64>,
) {
    loop {
        let f = match dtx::read_frame(&mut reader).await {
            Ok(f) => f,
            Err(e) => {
                tracing::debug!("remoteAXService closed: {e}");
                break;
            }
        };
        record_frame(opened_at, &last_frame_nanos);
        // half a message on the stream: nothing more is answered on it
        if write_torn.load(Ordering::SeqCst) {
            break;
        }
        let sel = f.selector();
        // a reply that can't be written in time: the link stopped, the session is done
        if let Some(b) = answer(&f, sel.as_deref())
            && !matches!(
                tokio::time::timeout(WRITE_TIMEOUT, async {
                    send_whole(&mut *writer.lock().await, &write_torn, &b).await
                })
                .await,
                Ok(Ok(()))
            )
        {
            break;
        }
        // The reply to a message of ours that asked for one (after the handshake, only the farewell does). The phone's
        // own invocations are on even conversations, so one numbered like ours is not taken for it
        if f.msg_type != dtx::MSG_INVOCATION && f.conversation % 2 == 1 {
            let mut w = waiter.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(&*w, Some(Waiting::Reply(id, _)) if *id == f.identifier)
                && let Some(Waiting::Reply(_, acked)) = w.take()
            {
                let _ = acked.send(());
            }
            continue;
        }
        if sel.as_deref() != Some("processDataFromRemoteDevice:") {
            continue;
        }
        // an NSData holding the archived response
        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
        let Some(r) = archive::decode(&inner).ok().as_ref().and_then(Response::from_obj) else { continue };
        tracing::debug!(
            "remoteAXService: response to request type {}, notification {}, error {}, result {}",
            r.request_type,
            r.notification,
            r.error,
            describe(&r.result)
        );
        if let Some(dump) = r.result.field("treeDump").and_then(Obj::as_array) {
            let kind = r.result.field("treeDumpType").and_then(Obj::as_str).unwrap_or("");
            if let Some(tree) = tree::from_dump(dump, kind) {
                pushes.send_replace(Some(Arc::new(PushedAt { tree, at: Instant::now() })));
            }
            continue;
        }
        if r.notification != 0 || r.request_type == request::TREE_DUMP {
            continue;
        }
        if let Some(Waiting::Responses(w)) = waiter.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = w.send(r);
        }
    }
    waiter.lock().unwrap_or_else(|p| p.into_inner()).take();
    closed.send_replace(true);
}

/// A result's shape for the debug log: its class and field names (no screen text)
fn describe(o: &Obj) -> String {
    match o {
        Obj::Object { class, fields } => {
            format!("{class}{{{}}}", fields.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(","))
        }
        Obj::Array(a) => format!("[{} items]", a.len()),
        Obj::Dict(d) => format!("{{{} entries}}", d.len()),
        Obj::Null => "null".into(),
        _ => "scalar".into(),
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Session<S> {
    /// Registers for the next answers, once the stream is known to be open (checked after registering: a stream
    /// that closed in between would otherwise leave the request waiting out its timeout)
    fn start(&self) -> Result<(mpsc::UnboundedReceiver<Response>, InFlight<'_>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.waiter.lock().unwrap_or_else(|p| p.into_inner()) = Some(Waiting::Responses(tx));
        let flight = InFlight {
            abandoned: &self.abandoned,
            write_torn: &self.write_torn,
            waiter: &self.waiter,
            reader: &self.reader,
            done: false,
        };
        if self.is_closed() {
            flight.done();
            return Err(AxError::Closed);
        }
        Ok((rx, flight))
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow() || self.abandoned.load(Ordering::SeqCst)
    }

    /// Nothing was left half written: the reader goes on, so the farewell can still be acknowledged
    fn abandon(&self) {
        self.abandoned.store(true, Ordering::SeqCst);
    }

    /// Writes whole messages onto the stream ([`send_whole`])
    async fn write(&self, bytes: &[u8]) -> Result<()> {
        send_whole(&mut *self.writer.lock().await, &self.write_torn, bytes).await
    }

    fn timeout_detail(
        &self,
        op: TimeoutOp,
        phase: TimeoutPhase,
        started: Instant,
        budget: Duration,
        skipped_replies: usize,
    ) -> TimeoutDetail {
        build_timeout_detail(self.opened_at, &self.last_frame_nanos, op, phase, started, budget, skipped_replies)
    }

    /// Waits up to `timeout` for a tree pushed after `since`, preferring a complete one: an initial tree is
    /// returned only when no complete one follows within `timeout`
    pub async fn wait_push(&self, since: Instant, timeout: Duration) -> Option<Arc<PushedAt>> {
        let mut rx = self.pushes.clone();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let cur = rx.borrow_and_update().clone();
            if let Some(p) = &cur
                && p.at > since
                && !p.tree.initial
            {
                return cur;
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => continue,
                _ => return cur.filter(|p| p.at > since),
            }
        }
    }

    /// One request, answered within `REQUEST_TIMEOUT`. An answer to another request (one that came too late
    /// for it) is passed over
    pub async fn request(
        &self,
        request_type: i64,
        object: Option<ObjectRef>,
        params: &[(&str, Param)],
    ) -> Result<Response> {
        self.request_within(request_type, object, params, REQUEST_TIMEOUT).await
    }

    /// Like [`Self::request`], bounding lock acquisition, socket send, and reply wait to a single `budget`.
    pub async fn request_within(
        &self,
        request_type: i64,
        object: Option<ObjectRef>,
        params: &[(&str, Param)],
        budget: Duration,
    ) -> Result<Response> {
        self.request_matching_within(request_type, object, params, budget, |_| true).await
    }

    async fn request_matching_within<F>(
        &self,
        request_type: i64,
        object: Option<ObjectRef>,
        params: &[(&str, Param)],
        budget: Duration,
        mut accept: F,
    ) -> Result<Response>
    where
        F: FnMut(&Response) -> bool,
    {
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        let started = Instant::now();
        let started_tokio = tokio::time::Instant::now();
        let deadline = started_tokio + budget;
        let op = TimeoutOp::from_request_type(request_type);
        let _one = match tokio::time::timeout_at(deadline, self.requests.lock()).await {
            Ok(g) => g,
            Err(_) => return Err(AxError::Timeout(self.timeout_detail(op, TimeoutPhase::Lock, started, budget, 0))),
        };
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        if self.stale_request_types.lock().unwrap_or_else(|p| p.into_inner()).contains(&request_type) {
            // A previous request of this exact type timed out on the wire; late replies (especially errors or unkeyed
            // responses like `APP_OBJECT` / `FRONTMOST_APP`) cannot be safely distinguished, so force a clean session.
            self.abandon();
            return Err(AxError::Closed);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AxError::Timeout(self.timeout_detail(op, TimeoutPhase::Budget, started, budget, 0)));
        }
        let (mut rx, flight) = self.start()?;
        let mut closed = self.closed.clone();
        let r = async {
            let body = archive::encode_data(&archive::encode_request(request_type, 0, object, params, CLIENT_TYPE));
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let msg = dtx::invocation(id, "processDataFromHost:", vec![body], false);
            let per_write = tokio::time::Instant::now() + WRITE_TIMEOUT;
            let write_deadline = per_write.min(deadline);
            let write_budget = write_deadline.saturating_duration_since(started_tokio);
            match tokio::time::timeout_at(write_deadline, self.write(&msg)).await {
                Ok(r) => r?,
                Err(_) => {
                    return Err(write_stalled(self.timeout_detail(op, TimeoutPhase::Write, started, write_budget, 0)));
                }
            }
            let mut skipped_replies = 0usize;
            loop {
                let r = tokio::select! {
                    r = tokio::time::timeout_at(deadline, rx.recv()) => match r {
                        Ok(Some(r)) => r,
                        Ok(None) => return Err(AxError::Closed),
                        Err(_) => {
                            self.stale_request_types.lock().unwrap_or_else(|p| p.into_inner()).insert(request_type);
                            return Ok(Err(AxError::Timeout(self.timeout_detail(
                                op,
                                TimeoutPhase::Reply,
                                started,
                                budget,
                                skipped_replies,
                            ))));
                        }
                    },
                    _ = closed.wait_for(|c| *c) => return Err(AxError::Closed),
                };
                let same_object = object.is_none_or(|o| r.object.is_none_or(|a| (a.pid, a.id) == (o.pid, o.id)));
                if r.request_type == request_type && same_object && accept(&r) {
                    return Ok(Ok(r));
                }
                skipped_replies += 1;
                tracing::debug!("remoteAXService: passed over a late answer to request type {}", r.request_type);
            }
        }
        .await;
        // written whole: an unanswered request (a timeout) leaves the stream as it was; a late answer is passed over
        let r = match r {
            Ok(r) => {
                flight.done();
                r
            }
            Err(e) => return Err(e),
        };
        let r = r?;
        if r.error != 0 {
            return Err(AxError::Protocol(format!("request type {request_type} failed: error {}", r.error)));
        }
        Ok(r)
    }

    /// The frontmost application's element, bounded to `budget.min(REQUEST_TIMEOUT)`.
    pub async fn frontmost_app_within(&self, budget: Duration) -> Result<ObjectRef> {
        let r = self.request_within(request::FRONTMOST_APP, None, &[], budget.min(REQUEST_TIMEOUT)).await?;
        tree::object_ref(&r.result).ok_or_else(|| AxError::Protocol("no frontmost app".into()))
    }

    /// The application element of process `pid` (in front or not), bounded to `budget.min(REQUEST_TIMEOUT)`.
    pub async fn app_object_within(&self, pid: i64, budget: Duration) -> Result<ObjectRef> {
        let r = self
            .request_matching_within(
                request::APP_OBJECT,
                None,
                &[("pid", Param::Int(pid))],
                budget.min(REQUEST_TIMEOUT),
                // Sessions with a prior timed-out `APP_OBJECT` are already abandoned by `request_matching_within`, so
                // an untainted session safely accepts explicit empty/error answers while still skipping stray objects
                // belonging to another PID.
                |r| r.error != 0 || tree::object_ref(&r.result).is_none_or(|o| o.pid == pid),
            )
            .await
            .map_err(|e| match e {
                AxError::Protocol(msg) => AxError::Protocol(format!("no application element for pid {pid} ({msg})")),
                other => other,
            })?;
        match tree::object_ref(&r.result) {
            Some(o) if o.pid == pid => Ok(o),
            Some(o) => Err(AxError::Protocol(format!("application element pid mismatch: wanted {pid}, got {}", o.pid))),
            None => Err(AxError::Protocol(format!("no application element for pid {pid}"))),
        }
    }

    /// `root` and the elements under it, depth first in reading order, each with [`attr::WALK`]: at most `limit` of
    /// them, within `budget`. Requests are pipelined with a sliding window of up to `BATCH` in flight. Elements with
    /// any of the traits `prune` are listed, but not walked into. Returns the specific [`WalkCutoff`] reason when the
    /// walk stopped early.
    ///
    /// This is how the screen is read: the phone pushes a tree by itself only when the frontmost app changes (and on
    /// connecting), not when an app changes its own screen (iPhone 15 Pro Max, iOS 27.2.1, 2026-11-15).
    /// Asking for a tree dump (request type 11) closes the connection
    pub async fn walk_report(
        &self,
        root: ObjectRef,
        limit: usize,
        budget: Duration,
        prune: u64,
    ) -> Result<(Vec<Element>, Option<WalkCutoff>)> {
        self.walk_report_attrs(root, limit, budget, prune, &attr::WALK, None).await
    }

    /// Same as [`Self::walk_report`], plus prunes subtrees whose positive non-zero `frame` lies completely
    /// outside `viewport` (`(width, height)` in screen points, with a 20 pt margin), skipping off-screen
    /// list cells before fetching their descendants over the wire.
    pub async fn walk_report_in_viewport(
        &self,
        root: ObjectRef,
        limit: usize,
        budget: Duration,
        prune: u64,
        viewport: Option<(f64, f64)>,
    ) -> Result<(Vec<Element>, Option<WalkCutoff>)> {
        self.walk_report_attrs(root, limit, budget, prune, &attr::WALK, viewport).await
    }

    async fn walk_report_attrs(
        &self,
        root: ObjectRef,
        limit: usize,
        budget: Duration,
        prune: u64,
        walk_attrs: &[i64],
        viewport: Option<(f64, f64)>,
    ) -> Result<(Vec<Element>, Option<WalkCutoff>)> {
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        if limit == 0 {
            return Ok((Vec::new(), Some(WalkCutoff::ElementLimit)));
        }
        let deadline = tokio::time::Instant::now() + budget;
        let _one = match tokio::time::timeout_at(deadline, self.requests.lock()).await {
            Ok(g) => g,
            Err(_) => return Ok((Vec::new(), Some(WalkCutoff::Timeout))),
        };
        if self.is_closed() {
            return Err(AxError::Closed);
        }
        if self.stale_request_types.lock().unwrap_or_else(|p| p.into_inner()).contains(&request::ATTRIBUTES) {
            self.abandon();
            return Err(AxError::Closed);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok((Vec::new(), Some(WalkCutoff::Timeout)));
        }

        let mut parsed: HashMap<(i64, u64), (Element, Vec<ObjectRef>)> = HashMap::new();
        let mut seen = HashSet::from([(root.pid, root.id)]);
        let mut frontier: VecDeque<(ObjectRef, usize, Option<ObjectRef>)> = VecDeque::from([(root, 0, None)]);
        let mut missing: Vec<(ObjectRef, ObjectRef)> = Vec::new();
        let mut cutoff = None;
        // Set whenever we stop early with in-flight requests or an interrupted write on the wire, so dropping
        // `InFlight` without `done()` marks this session closed and prevents late replies from polluting the next read.
        let mut leave_abandoned = false;

        let (mut rx, flight) = self.start()?;
        let mut closed = self.closed.clone();
        let params = [("attributes", Param::Ints(walk_attrs.to_vec()))];
        let mut pending: PendingMap<(usize, Option<ObjectRef>)> = PendingMap::new();
        let mut write_buf = Vec::new();
        let mut stop_dispatch = false;
        let mut batch_skipped = 0usize;

        let walk_res: Result<Result<()>> = async {
            loop {
                if tokio::time::Instant::now() >= deadline {
                    if !pending.is_empty() || !frontier.is_empty() {
                        cutoff.get_or_insert(WalkCutoff::Timeout);
                        if !pending.is_empty() {
                            leave_abandoned = true;
                        }
                    }
                    break;
                }

                if !stop_dispatch && !frontier.is_empty() {
                    if parsed.len() >= limit {
                        cutoff = Some(WalkCutoff::ElementLimit);
                        stop_dispatch = true;
                    } else {
                        let avail_window = BATCH.saturating_sub(pending.len());
                        let avail_limit = limit.saturating_sub(parsed.len() + pending.len());
                        let to_send = frontier.len().min(avail_window).min(avail_limit);
                        if to_send > 0 {
                            write_buf.clear();
                            for _ in 0..to_send {
                                let Some((o, depth, parent)) = frontier.pop_front() else { break };
                                let req =
                                    archive::encode_request(request::ATTRIBUTES, 0, Some(o), &params, CLIENT_TYPE);
                                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                                write_buf.extend_from_slice(&dtx::invocation(
                                    id,
                                    "processDataFromHost:",
                                    vec![archive::encode_data(&req)],
                                    false,
                                ));
                                pending.insert(o, (depth, parent));
                            }
                            let write_started = Instant::now();
                            let now = tokio::time::Instant::now();
                            let write_wait = WRITE_TIMEOUT + Duration::from_millis(5) * to_send as u32;
                            let per_write_deadline = now + write_wait;
                            let write_deadline = per_write_deadline.min(deadline);
                            let write_budget = write_deadline.saturating_duration_since(now);
                            match tokio::time::timeout_at(write_deadline, self.write(&write_buf)).await {
                                Ok(r) => r?,
                                Err(_) if !parsed.is_empty() && deadline <= per_write_deadline => {
                                    cutoff.get_or_insert(WalkCutoff::Timeout);
                                    leave_abandoned = true;
                                    break;
                                }
                                Err(_) => {
                                    return Err(write_stalled(self.timeout_detail(
                                        TimeoutOp::Attributes,
                                        TimeoutPhase::Write,
                                        write_started,
                                        write_budget,
                                        0,
                                    )));
                                }
                            }
                        }
                    }
                }

                if pending.is_empty() {
                    break;
                }

                let now = tokio::time::Instant::now();
                if now >= deadline {
                    cutoff.get_or_insert(WalkCutoff::Timeout);
                    leave_abandoned = true;
                    break;
                }
                let recv_started = Instant::now();
                let recv_wait = REQUEST_TIMEOUT + Duration::from_millis(20) * pending.len() as u32;
                let per_batch_deadline = now + recv_wait;
                let recv_deadline = per_batch_deadline.min(deadline);
                let first = tokio::select! {
                    r = tokio::time::timeout_at(recv_deadline, rx.recv()) => match r {
                        Ok(Some(r)) => r,
                        Ok(None) => return Err(AxError::Closed),
                        Err(_) if deadline <= per_batch_deadline => {
                            cutoff.get_or_insert(WalkCutoff::Timeout);
                            leave_abandoned = true;
                            break;
                        }
                        Err(_) => {
                            return Ok(Err(AxError::Timeout(self.timeout_detail(
                                TimeoutOp::Attributes,
                                TimeoutPhase::Reply,
                                recv_started,
                                recv_wait,
                                batch_skipped,
                            ))));
                        }
                    },
                    _ = closed.wait_for(|c| *c) => return Err(AxError::Closed),
                };

                let mut process = |r: Response| -> bool {
                    if r.request_type != request::ATTRIBUTES {
                        batch_skipped += 1;
                        return pending.is_empty();
                    }
                    let Some(entry) = pending.take(r.object) else {
                        batch_skipped += 1;
                        return pending.is_empty();
                    };
                    batch_skipped = 0;
                    let (o, (depth, parent)) = (entry.object, entry.meta);
                    if r.error != 0 {
                        if let Some(parent) = parent {
                            missing.push((parent, o));
                        } else {
                            cutoff.get_or_insert(WalkCutoff::Unreadable);
                        }
                        return pending.is_empty();
                    }
                    let (e, kids) = tree::element(Some(o), &r.result, None, depth);
                    let offscreen = depth > 0
                        && e.traits & tree::trait_bit::REMOTE_HOST == 0
                        && matches!(
                            (viewport, e.frame),
                            (Some((sw, sh)), Some((x, y, w, h)))
                                if sw > 100.0 && sh > 100.0 && w > 1.0 && h > 1.0
                                    && (x + w <= -20.0 || x >= sw + 20.0 || y + h <= -20.0 || y >= sh + 20.0)
                        );
                    let pruned = (depth > 0 && e.traits & prune != 0) || offscreen;
                    if !pruned {
                        if depth >= 40 {
                            if !kids.is_empty() {
                                cutoff.get_or_insert(WalkCutoff::DepthLimit);
                            }
                        } else {
                            for k in &kids {
                                if seen.insert((k.pid, k.id)) {
                                    frontier.push_back((*k, depth + 1, Some(o)));
                                }
                            }
                        }
                    }
                    parsed.insert((o.pid, o.id), (e, kids));
                    pending.is_empty()
                };

                let mut done = process(first);
                // Drain any already-received replies so newly discovered children flush together
                while !done {
                    match rx.try_recv() {
                        Ok(r) => done = process(r),
                        Err(_) => break,
                    }
                }
            }

            // An attribute error alone cannot distinguish a removed child from an unreadable live one.
            // Re-read each affected parent once under the SAME lock and unified deadline.
            if cutoff.is_none() && !missing.is_empty() {
                if tokio::time::Instant::now() >= deadline {
                    cutoff = Some(WalkCutoff::Timeout);
                } else {
                    let mut recheck_pending: PendingMap<()> = PendingMap::new();
                    write_buf.clear();
                    for &(parent, _) in &missing {
                        if recheck_pending.contains(parent) {
                            continue;
                        }
                        let req = archive::encode_request(request::ATTRIBUTES, 0, Some(parent), &params, CLIENT_TYPE);
                        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                        write_buf.extend_from_slice(&dtx::invocation(
                            id,
                            "processDataFromHost:",
                            vec![archive::encode_data(&req)],
                            false,
                        ));
                        recheck_pending.insert(parent, ());
                    }
                    let count = recheck_pending.len() as u32;
                    let write_started = Instant::now();
                    let now = tokio::time::Instant::now();
                    let write_wait = WRITE_TIMEOUT + Duration::from_millis(5) * count;
                    let per_write_deadline = now + write_wait;
                    let write_deadline = per_write_deadline.min(deadline);
                    let write_budget = write_deadline.saturating_duration_since(now);
                    let wrote = match tokio::time::timeout_at(write_deadline, self.write(&write_buf)).await {
                        Ok(r) => {
                            r?;
                            true
                        }
                        Err(_) if deadline <= per_write_deadline => {
                            cutoff = Some(WalkCutoff::Timeout);
                            leave_abandoned = true;
                            false
                        }
                        Err(_) => {
                            return Err(write_stalled(self.timeout_detail(
                                TimeoutOp::Attributes,
                                TimeoutPhase::Write,
                                write_started,
                                write_budget,
                                0,
                            )));
                        }
                    };
                    if wrote {
                        let mut fresh = HashMap::new();
                        let recheck_started = Instant::now();
                        let recheck_wait = REQUEST_TIMEOUT + Duration::from_millis(20) * count;
                        let per_batch_deadline = tokio::time::Instant::now() + recheck_wait;
                        let recv_deadline = per_batch_deadline.min(deadline);
                        let mut recheck_skipped = 0usize;
                        while !recheck_pending.is_empty() {
                            if tokio::time::Instant::now() >= deadline {
                                cutoff = Some(WalkCutoff::Timeout);
                                leave_abandoned = true;
                                break;
                            }
                            let r = tokio::select! {
                                r = tokio::time::timeout_at(recv_deadline, rx.recv()) => match r {
                                    Ok(Some(r)) => r,
                                    Ok(None) => return Err(AxError::Closed),
                                    Err(_) if deadline <= per_batch_deadline => {
                                        cutoff = Some(WalkCutoff::Timeout);
                                        leave_abandoned = true;
                                        break;
                                    }
                                    Err(_) => {
                                        return Ok(Err(AxError::Timeout(self.timeout_detail(
                                            TimeoutOp::Attributes,
                                            TimeoutPhase::Reply,
                                            recheck_started,
                                            recheck_wait,
                                            recheck_skipped,
                                        ))));
                                    }
                                },
                                _ = closed.wait_for(|c| *c) => return Err(AxError::Closed),
                            };
                            if r.request_type != request::ATTRIBUTES {
                                recheck_skipped += 1;
                                continue;
                            }
                            let Some(entry) = recheck_pending.take(r.object) else {
                                recheck_skipped += 1;
                                continue;
                            };
                            if r.error == 0 {
                                fresh.insert(entry.object, r.result);
                            }
                        }
                        if cutoff.is_none() {
                            let all_gone = missing.iter().all(|(parent, child)| {
                                fresh.get(parent).is_some_and(|a| {
                                    let (_, kids) = tree::element(Some(*parent), a, None, 0);
                                    !kids.contains(child) && kids.iter().all(|k| seen.contains(&(k.pid, k.id)))
                                })
                            });
                            if !all_gone {
                                cutoff = Some(WalkCutoff::Unreadable);
                            }
                        }
                    }
                }
            }
            Ok(Ok(()))
        }
        .await;

        match walk_res {
            Ok(Ok(())) => {
                if !leave_abandoned {
                    flight.done();
                }
                Ok((tree::assemble_parsed(root, parsed), cutoff))
            }
            Ok(Err(e)) => {
                // Single-batch timeout leaves unanswered attributes requests in flight: abandon the session so late
                // replies cannot collide with a subsequent walk on the same objects.
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// The elements under `root` as [`Self::walk_report`] reads them, without the root (the `parent` indexes point
    /// into the returned list, `None` for the root's children), returning the specific [`WalkCutoff`] reason when the
    /// walk stopped early
    pub async fn walk_children_report(
        &self,
        root: ObjectRef,
        limit: usize,
        budget: Duration,
        prune: u64,
    ) -> Result<(Vec<Element>, Option<WalkCutoff>)> {
        let (mut els, cutoff) = self.walk_report_attrs(root, limit + 1, budget, prune, &attr::OVERLAY, None).await?;
        if !els.is_empty() {
            els.remove(0);
        }
        for e in &mut els {
            e.parent = e.parent.and_then(|p| p.checked_sub(1));
        }
        Ok((els, cutoff))
    }

    /// Tells the phone this client no longer needs accessibility (it then closes the connection), waiting up to 1 s
    /// for it to acknowledge
    pub async fn close(&self) {
        self.close_within(Duration::from_secs(1)).await;
    }

    /// Like [`Self::close`], within `budget` (at most 1 s; zero writes nothing and does not wait). The farewell asks
    /// for a reply and is waited for: a write only hands the bytes to the tunnel, which may be torn down right after
    /// without ever resending them, and a phone that never hears it keeps serving accessibility (SpringBoard busy,
    /// the home screen sluggish). It goes out after an abandoned wait too (the stream is sound), but not after a
    /// torn write (half a message may be on the stream). When the reader has already stopped it is written without
    /// waiting, as nothing would hear the acknowledgement
    pub async fn close_within(&self, budget: Duration) {
        let deadline = tokio::time::Instant::now() + budget.min(Duration::from_secs(1));
        if !budget.is_zero()
            && !self.write_torn.load(Ordering::SeqCst)
            && let Ok(_one) = tokio::time::timeout_at(deadline, self.requests.lock()).await
        {
            let no = archive::encode_scalar(Value::Boolean(false));
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let msg = dtx::invocation(id, "clientNeedsAccessibility:", vec![no], true);
            let (tx, acked) = oneshot::channel();
            *self.waiter.lock().unwrap_or_else(|p| p.into_inner()) = Some(Waiting::Reply(id, tx));
            // registered first, then checked: a reader that stopped in between would leave the wait to its timeout
            let listening = !*self.closed.borrow() && !self.reader.is_finished();
            let wrote = matches!(tokio::time::timeout_at(deadline, self.write(&msg)).await, Ok(Ok(())));
            if wrote && listening {
                let heard = matches!(tokio::time::timeout_at(deadline, acked).await, Ok(Ok(())));
                tracing::debug!("remoteAXService: farewell {}", if heard { "acknowledged" } else { "unanswered" });
            }
            self.waiter.lock().unwrap_or_else(|p| p.into_inner()).take();
        }
        self.reader.abort();
    }

    /// [`Self::close`], then waits for the reader to let go of the stream: once this returns nothing holds it any
    /// more, so its close (the FIN) is queued on the tunnel before whatever the caller does next, such as closing
    /// the tunnel
    pub async fn close_and_release(mut self) {
        self.close().await;
        let _ = (&mut self.reader).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phone that answers the handshake and then reads everything without answering, until `hang_up` fires
    async fn phone(hang_up: tokio::sync::oneshot::Receiver<()>) -> Session<tokio::io::DuplexStream> {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let serve = async {
                while let Ok(f) = dtx::read_frame(&mut r).await {
                    if f.selector().as_deref() == Some("deviceAPIVersion") {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                }
            };
            tokio::select! {
                () = serve => {}
                _ = hang_up => {}
            }
        });
        Session::connect(ours, Duration::from_secs(2)).await.unwrap()
    }

    /// A request dropped halfway (a background check that gave way to an action) leaves the stream in an unknown
    /// state: the session counts as closed, so the next request opens a new one instead of reading a stale answer
    #[tokio::test]
    async fn a_cancelled_request_abandons_the_session() {
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;
        assert!(!s.is_closed());
        let cancelled = tokio::time::timeout(Duration::from_millis(50), s.request(request::FRONTMOST_APP, None, &[]));
        assert!(cancelled.await.is_err());
        assert!(s.is_closed(), "abandoned");
        assert!(matches!(s.request(request::FRONTMOST_APP, None, &[]).await, Err(AxError::Closed)));
        // written whole, only its wait given up: the stream is sound and the reader stays for the farewell
        assert!(!s.write_torn.load(Ordering::SeqCst));
        assert!(!s.reader.is_finished());
        s.close_within(Duration::from_millis(50)).await;
        // nothing reads or answers on that stream any more
        tokio::time::timeout(Duration::from_secs(1), async {
            while !s.reader.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the reader stopped");
    }

    /// What a farewell phone does when `clientNeedsAccessibility: NO` arrives
    #[derive(Clone, Copy)]
    enum Farewell {
        /// Acknowledges it after this long
        AckAfter(Duration),
        /// Never answers it
        Ignore,
        /// First sends what must not count as its acknowledgement (a late translator answer, an invocation of the
        /// phone's own numbered like it, the reply to another message of ours), then acknowledges it after this long
        DecoysThenAckAfter(Duration),
    }

    /// A phone that answers the handshake and leaves requests unanswered; every `clientNeedsAccessibility: NO` it reads
    /// is reported on the returned channel (its `expects_reply` flag), then handled as `farewell` says
    async fn farewell_phone(farewell: Farewell) -> (Session<tokio::io::DuplexStream>, mpsc::UnboundedReceiver<bool>) {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let (seen_tx, seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("clientNeedsAccessibility:") if f.first_arg() == Some(Obj::Bool(false)) => {
                        let _ = seen_tx.send(f.expects_reply);
                        let wait = match farewell {
                            Farewell::Ignore => continue,
                            Farewell::AckAfter(d) => d,
                            Farewell::DecoysThenAckAfter(d) => {
                                let obj = ObjectRef { pid: 1, id: 1, is_app: true };
                                let late = vec![archive::encode_data(&encode_app_object_reply(obj))];
                                let mut own = dtx::invocation(f.identifier, "hostAPIVersion", Vec::new(), true);
                                own.extend(dtx::invocation(f.identifier, "processDataFromRemoteDevice:", late, false));
                                let earlier = Frame { identifier: f.identifier - 1, ..f.clone() };
                                own.extend(dtx::reply(&earlier, None));
                                let _ = send(&mut w, &own).await;
                                d
                            }
                        };
                        tokio::time::sleep(wait).await;
                        let _ = send(&mut w, &dtx::reply(&f, None)).await;
                    }
                    _ => {}
                }
            }
        });
        (Session::connect(ours, Duration::from_secs(2)).await.unwrap(), seen)
    }

    /// The next farewell the phone read (its `expects_reply` flag), if one comes within a second
    async fn heard(seen: &mut mpsc::UnboundedReceiver<bool>) -> Option<bool> {
        tokio::time::timeout(Duration::from_secs(1), seen.recv()).await.ok().flatten()
    }

    /// The farewell asks for a reply and closing waits until it comes: only then is it known to have arrived
    #[tokio::test]
    async fn close_waits_for_the_farewell_to_be_acknowledged() {
        let (s, mut seen) = farewell_phone(Farewell::AckAfter(Duration::from_millis(150))).await;
        let t0 = Instant::now();
        s.close().await;
        let took = t0.elapsed();
        assert_eq!(heard(&mut seen).await, Some(true), "sent once, asking for a reply");
        assert!(took >= Duration::from_millis(150), "returned before the acknowledgement: {took:?}");
        assert!(took < Duration::from_millis(900), "kept waiting after the acknowledgement: {took:?}");
    }

    /// A phone that never acknowledges keeps closing no longer than its budget
    #[tokio::test]
    async fn an_unanswered_farewell_ends_with_the_budget() {
        let (s, mut seen) = farewell_phone(Farewell::Ignore).await;
        let t0 = Instant::now();
        s.close_within(Duration::from_millis(200)).await;
        let took = t0.elapsed();
        assert_eq!(heard(&mut seen).await, Some(true));
        assert!(took >= Duration::from_millis(190) && took < Duration::from_millis(500), "{took:?}");
        // a zero budget writes nothing and does not wait
        let (s, mut seen) = farewell_phone(Farewell::Ignore).await;
        let t0 = Instant::now();
        s.close_within(Duration::ZERO).await;
        assert!(t0.elapsed() < Duration::from_millis(100), "{:?}", t0.elapsed());
        drop(s);
        assert_eq!(heard(&mut seen).await, None, "no farewell");
    }

    /// A request written whole whose wait was given up (an action interrupting a background check) abandons the
    /// session, but the stream is sound: the farewell still goes out and is acknowledged
    #[tokio::test]
    async fn an_abandoned_wait_still_says_goodbye() {
        let (s, mut seen) = farewell_phone(Farewell::AckAfter(Duration::ZERO)).await;
        let cancelled = tokio::time::timeout(Duration::from_millis(50), s.request(request::FRONTMOST_APP, None, &[]));
        assert!(cancelled.await.is_err());
        assert!(s.is_closed(), "abandoned");
        let t0 = Instant::now();
        s.close().await;
        assert_eq!(heard(&mut seen).await, Some(true));
        assert!(t0.elapsed() < Duration::from_millis(500), "acknowledged at once: {:?}", t0.elapsed());
    }

    /// Answers that were waiting elsewhere (a late translator answer, the phone's own invocations, a reply to an
    /// earlier message) are not taken for the farewell's acknowledgement
    #[tokio::test]
    async fn only_the_farewells_own_reply_acknowledges_it() {
        let (s, mut seen) = farewell_phone(Farewell::DecoysThenAckAfter(Duration::from_millis(200))).await;
        let cancelled = tokio::time::timeout(Duration::from_millis(50), s.request(request::FRONTMOST_APP, None, &[]));
        assert!(cancelled.await.is_err());
        let t0 = Instant::now();
        s.close().await;
        let took = t0.elapsed();
        assert_eq!(heard(&mut seen).await, Some(true));
        assert!(took >= Duration::from_millis(200), "a decoy ended the wait: {took:?}");
        assert!(took < Duration::from_millis(900), "{took:?}");
    }

    /// A write cut off halfway may leave half a message on the stream: nothing more is written, not even the
    /// farewell, and closing does not wait
    #[tokio::test]
    async fn a_torn_write_skips_the_farewell() {
        let (ours, theirs) = tokio::io::duplex(64);
        let (resume_tx, resume) = tokio::sync::oneshot::channel::<()>();
        let phone = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("clientNeedsAccessibility:") => break,
                    _ => {}
                }
            }
            // stop reading so the next write stalls, then take whatever else comes until the stream ends
            let _ = resume.await;
            let mut rest = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut r, &mut rest).await;
            rest
        });
        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        assert!(matches!(s.frontmost_app_within(Duration::from_millis(80)).await, Err(AxError::Io(_))));
        assert!(s.is_closed() && s.write_torn.load(Ordering::SeqCst));
        let _ = resume_tx.send(());
        let t0 = Instant::now();
        s.close_and_release().await;
        assert!(t0.elapsed() < Duration::from_millis(100), "{:?}", t0.elapsed());
        let rest = tokio::time::timeout(Duration::from_secs(1), phone).await.expect("stream ended").unwrap();
        let needle = b"clientNeedsAccessibility";
        assert!(!rest.windows(needle.len()).any(|w| w == needle), "a farewell followed the torn write");
    }

    /// Not answered in time (the service is stuck, which the daemon may restart it for): the request was written
    /// whole, so the session stays usable
    #[tokio::test]
    async fn an_unanswered_request_keeps_the_session() {
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;
        assert!(matches!(s.request(request::FRONTMOST_APP, None, &[]).await, Err(AxError::Timeout(_))));
        assert!(!s.is_closed());
    }

    /// The phone hangs up while a request waits: it ends at once, not when its time is up
    #[tokio::test]
    async fn a_closed_connection_ends_the_wait() {
        let (hang_up, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;
        let t0 = Instant::now();
        let asked = s.request(request::FRONTMOST_APP, None, &[]);
        let (r, ()) = tokio::join!(asked, async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = hang_up.send(());
        });
        assert!(matches!(r, Err(AxError::Closed)), "{r:?}");
        assert!(t0.elapsed() < REQUEST_TIMEOUT, "{:?}", t0.elapsed());
    }

    /// A mock phone backed by a tree map `(pid, id) -> (label, children)` with optional error/response-ordering/attr
    /// recording hooks for testing pipelined walks end-to-end over real DTX framing
    async fn tree_phone<F>(mut handler: F) -> Session<tokio::io::DuplexStream>
    where
        F: FnMut(ObjectRef, Vec<i64>) -> Vec<Vec<u8>> + Send + 'static,
    {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(Obj::as_int) != Some(request::ATTRIBUTES as i128) {
                            continue;
                        }
                        let Some(obj) = req.field("translation").and_then(tree::object_ref) else { continue };
                        let attrs = req
                            .field("parameters")
                            .and_then(|p| match p {
                                Obj::Dict(d) => {
                                    d.iter().find(|(k, _)| k.as_str() == Some("attributes")).map(|(_, v)| v)
                                }
                                _ => None,
                            })
                            .and_then(Obj::as_array)
                            .map(|a| a.iter().filter_map(Obj::as_int).map(|i| i as i64).collect())
                            .unwrap_or_default();
                        for resp in handler(obj, attrs) {
                            let id = next_id;
                            next_id += 1;
                            let msg = dtx::invocation(
                                id,
                                "processDataFromRemoteDevice:",
                                vec![archive::encode_data(&resp)],
                                false,
                            );
                            if send(&mut w, &msg).await.is_err() {
                                return;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
        Session::connect(ours, Duration::from_secs(2)).await.unwrap()
    }

    #[tokio::test]
    async fn pipelined_walk_handles_out_of_order_replies_and_element_limit() {
        let obj = |id, is_app| ObjectRef { pid: 42, id, is_app };
        // Build a 3-level tree: root(1) -> [2, 3]; 2 -> [4, 5]; 3 -> [6]
        let mut deferred: Option<Vec<u8>> = None;
        let seen_attrs: Arc<Mutex<Vec<usize>>> = Arc::default();
        let seen_attrs_phone = seen_attrs.clone();
        let s = tree_phone(move |o, attrs| {
            seen_attrs_phone.lock().unwrap().push(attrs.len());
            match o.id {
                1 => vec![archive::encode_attr_response(o, 0, Some("root"), &[obj(2, false), obj(3, false)])],
                // Hold reply for 2 until 3 arrives, then flush 3 before 2 (out-of-order!)
                2 => {
                    deferred = Some(archive::encode_attr_response(o, 0, Some("n2"), &[obj(4, false), obj(5, false)]));
                    Vec::new()
                }
                3 => {
                    let mut out = vec![archive::encode_attr_response(o, 0, Some("n3"), &[obj(6, false)])];
                    if let Some(d) = deferred.take() {
                        out.push(d);
                    }
                    out
                }
                4 => vec![archive::encode_attr_response(o, 0, Some("n4"), &[])],
                5 => vec![archive::encode_attr_response(o, 0, Some("n5"), &[])],
                6 => vec![archive::encode_attr_response(o, 0, Some("n6"), &[])],
                _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
            }
        })
        .await;

        let (els, cutoff) = s.walk_report(obj(1, true), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        let labels: Vec<&str> = els.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["root", "n2", "n4", "n5", "n3", "n6"]);
        assert!(seen_attrs.lock().unwrap().iter().all(|&n| n == attr::WALK.len()));

        // Element limit cuts off cleanly without leaving stray responses on the stream
        let (limited, cutoff) = s.walk_report(obj(1, true), 3, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::ElementLimit));
        assert_eq!(limited.len(), 3);

        // walk_children_report uses the leaner OVERLAY attribute set and drops the root
        seen_attrs.lock().unwrap().clear();
        let (kids, cutoff) = s.walk_children_report(obj(1, true), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        let labels: Vec<&str> = kids.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["n2", "n4", "n5", "n3", "n6"]);
        assert_eq!(kids[0].parent, None);
        assert_eq!(kids[1].parent, Some(0));
        assert!(seen_attrs.lock().unwrap().iter().all(|&n| n == attr::OVERLAY.len()));
    }

    #[tokio::test]
    async fn viewport_pruning_skips_offscreen_subtrees_but_keeps_onscreen_and_zero_frames() {
        let obj = |id, is_app| ObjectRef { pid: 42, id, is_app };
        let visited: Arc<Mutex<Vec<u64>>> = Arc::default();
        let visited_phone = visited.clone();
        // root(1) -> [onscreen(2), offscreen_cell(3), zero_wrapper(4)]
        // 2 -> [child_ok(5)], 3 -> [offscreen_child(6)], 4 -> [wrapped_ok(7)]
        let s = tree_phone(move |o, _| {
            visited_phone.lock().unwrap().push(o.id);
            match o.id {
                1 => vec![archive::encode_attr_response_with_frame(o, 0, Some("root"), &[obj(2, false), obj(3, false), obj(4, false)], Some((0.0, 0.0, 393.0, 852.0)))],
                2 => vec![archive::encode_attr_response_with_frame(o, 0, Some("onscreen"), &[obj(5, false)], Some((10.0, 100.0, 370.0, 80.0)))],
                3 => vec![archive::encode_attr_response_with_frame(o, 0, Some("offscreen_cell"), &[obj(6, false)], Some((10.0, 1200.0, 370.0, 120.0)))],
                4 => vec![archive::encode_attr_response_with_frame(o, 0, Some("zero_wrapper"), &[obj(7, false)], Some((0.0, 0.0, 0.0, 0.0)))],
                5 => vec![archive::encode_attr_response_with_frame(o, 0, Some("child_ok"), &[], Some((20.0, 110.0, 100.0, 40.0)))],
                6 => vec![archive::encode_attr_response_with_frame(o, 0, Some("offscreen_child"), &[], Some((20.0, 1210.0, 100.0, 40.0)))],
                7 => vec![archive::encode_attr_response_with_frame(o, 0, Some("wrapped_ok"), &[], Some((20.0, 300.0, 100.0, 40.0)))],
                _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
            }
        })
        .await;

        let (els, cutoff) = s
            .walk_report_in_viewport(obj(1, true), 100, Duration::from_secs(2), 0, Some((393.0, 852.0)))
            .await
            .unwrap();
        assert_eq!(cutoff, None);
        let labels: Vec<&str> = els.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["root", "onscreen", "child_ok", "offscreen_cell", "zero_wrapper", "wrapped_ok"]);
        assert!(!visited.lock().unwrap().contains(&6), "off-screen child must never be requested over the wire");
    }

    #[tokio::test]
    async fn pipelined_walk_reports_depth_limit_and_rechecks_missing_children() {
        let obj = |id| ObjectRef { pid: 7, id, is_app: id == 1 };
        // Chain of 43 elements (depth 0..42) exceeds the depth 40 cap
        let deep = tree_phone(move |o, _| {
            let kids = if o.id < 43 { vec![obj(o.id + 1)] } else { Vec::new() };
            vec![archive::encode_attr_response(o, 0, Some(&format!("d{}", o.id)), &kids)]
        })
        .await;
        let (els, cutoff) = deep.walk_report(obj(1), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::DepthLimit));
        assert_eq!(els.len(), 41);

        // Missing child that disappears on parent re-read -> complete walk (cutoff == None)
        let mut root_reads = 0usize;
        let transient = tree_phone(move |o, _| match o.id {
            1 => {
                root_reads += 1;
                let kids = if root_reads == 1 { vec![obj(2), obj(3)] } else { vec![obj(2)] };
                vec![archive::encode_attr_response(o, 0, Some("root"), &kids)]
            }
            2 => vec![archive::encode_attr_response(o, 0, Some("alive"), &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (els, cutoff) = transient.walk_report(obj(1), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, None);
        assert_eq!(els.len(), 2);

        // Missing child still listed on parent re-read -> WalkCutoff::Unreadable
        let unreadable = tree_phone(move |o, _| match o.id {
            1 => vec![archive::encode_attr_response(o, 0, Some("root"), &[obj(2), obj(3)])],
            2 => vec![archive::encode_attr_response(o, 0, Some("alive"), &[])],
            _ => vec![archive::encode_attr_response(o, -25212, None, &[])],
        })
        .await;
        let (_, cutoff) = unreadable.walk_report(obj(1), 100, Duration::from_secs(2), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Unreadable));
    }

    /// A mock phone that delays each reply asynchronously (simulating a slow device whose replies trickle in after
    /// all requests have already been dispatched).
    async fn slow_tree_phone<F>(mut handler: F) -> Session<tokio::io::DuplexStream>
    where
        F: FnMut(ObjectRef) -> (Duration, Vec<u8>) + Send + 'static,
    {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(Obj::as_int) != Some(request::ATTRIBUTES as i128) {
                            continue;
                        }
                        let Some(obj) = req.field("translation").and_then(tree::object_ref) else { continue };
                        let (delay, resp) = handler(obj);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        let id = next_id;
                        next_id += 1;
                        let msg = dtx::invocation(
                            id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&resp)],
                            false,
                        );
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });
        Session::connect(ours, Duration::from_secs(2)).await.unwrap()
    }

    /// P2 regression: a 21-node tree whose replies trickle in slower than the walk budget (even after all 20 child
    /// requests have already been dispatched) must cut off at the budget with `WalkCutoff::Timeout`, return the nodes
    /// already received, and abandon the session so late replies cannot poison the next read.
    #[tokio::test]
    async fn slow_tree_walk_honors_total_budget_and_isolates_late_replies() {
        let obj = |id| ObjectRef { pid: 77, id, is_app: id == 1 };
        let children: Vec<ObjectRef> = (2..=21).map(obj).collect();
        let s = slow_tree_phone(move |o| {
            if o.id == 1 {
                (Duration::ZERO, archive::encode_attr_response(o, 0, Some("root"), &children))
            } else {
                // 20 children * 25ms = 500ms total (> 180ms budget), yet each reply is well below REQUEST_TIMEOUT.
                (Duration::from_millis(25), archive::encode_attr_response(o, 0, Some(&format!("c{}", o.id)), &[]))
            }
        })
        .await;

        let budget = Duration::from_millis(180);
        let t0 = Instant::now();
        let (els, cutoff) = s.walk_report(obj(1), 400, budget, 0).await.unwrap();
        let elapsed = t0.elapsed();

        assert_eq!(cutoff, Some(WalkCutoff::Timeout), "must report Timeout once total budget expires");
        assert!(elapsed < Duration::from_millis(380), "walk overran budget: {elapsed:?}");
        assert!(!els.is_empty() && els.len() < 21, "should return partial tree read before budget, got {}", els.len());
        assert!(s.is_closed(), "session with in-flight late replies must be abandoned to prevent poisoning next read");
        assert!(matches!(s.walk_report(obj(1), 400, budget, 0).await, Err(AxError::Closed)));
    }

    /// Unified deadline covers lock acquisition and parent re-reads as well.
    #[tokio::test]
    async fn walk_budget_bounds_lock_wait_and_parent_reread() {
        let obj = |id| ObjectRef { pid: 88, id, is_app: id == 1 };

        // 1. Waiting on `self.requests` past the budget returns Timeout without abandoning a healthy session.
        let s = tree_phone(move |o, _| vec![archive::encode_attr_response(o, 0, Some("root"), &[])]).await;
        let held = s.requests.lock().await;
        let t0 = Instant::now();
        let (els, cutoff) = s.walk_report(obj(1), 400, Duration::from_millis(60), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Timeout));
        assert!(els.is_empty());
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert!(!s.is_closed(), "no wire traffic occurred, so the session remains reusable");
        drop(held);
        let (els, cutoff) = s.walk_report(obj(1), 400, Duration::from_secs(1), 0).await.unwrap();
        assert_eq!(cutoff, None);
        assert_eq!(els.len(), 1);

        // 2. Parent re-read for a missing child shares the same deadline and abandons on expiry.
        let mut root_hits = 0usize;
        let slow_reread = slow_tree_phone(move |o| match o.id {
            1 => {
                root_hits += 1;
                if root_hits == 1 {
                    (Duration::ZERO, archive::encode_attr_response(o, 0, Some("root"), &[obj(2), obj(3)]))
                } else {
                    // Slow re-read exceeds remaining budget (well below REQUEST_TIMEOUT).
                    (Duration::from_millis(300), archive::encode_attr_response(o, 0, Some("root"), &[obj(2)]))
                }
            }
            2 => (Duration::ZERO, archive::encode_attr_response(o, 0, Some("alive"), &[])),
            _ => (Duration::ZERO, archive::encode_attr_response(o, -25212, None, &[])),
        })
        .await;
        let t0 = Instant::now();
        let (els, cutoff) = slow_reread.walk_report(obj(1), 400, Duration::from_millis(120), 0).await.unwrap();
        assert_eq!(cutoff, Some(WalkCutoff::Timeout));
        assert!(t0.elapsed() < Duration::from_millis(260), "parent re-read overran budget: {:?}", t0.elapsed());
        assert_eq!(els.len(), 2, "root and alive child preserved");
        assert!(slow_reread.is_closed(), "in-flight parent re-read abandoned session");
    }

    /// P2 regression: `frontmost_app_within`, `app_object_within`, and `close_within` strictly honor caller-supplied
    /// remaining budgets instead of falling back to full `REQUEST_TIMEOUT` (2 s) or `close` (1 s).
    #[tokio::test]
    async fn request_within_and_close_within_honor_caller_budget() {
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;

        let t0 = Instant::now();
        let err = s.frontmost_app_within(Duration::from_millis(120)).await.unwrap_err();
        assert!(matches!(err, AxError::Timeout(_)), "{err:?}");
        assert!(t0.elapsed() < Duration::from_millis(350), "frontmost_app_within overran: {:?}", t0.elapsed());
        assert!(!s.is_closed(), "read timeout after clean write keeps session open");

        let t1 = Instant::now();
        let err = s.app_object_within(42, Duration::from_millis(120)).await.unwrap_err();
        assert!(matches!(err, AxError::Timeout(_)), "{err:?}");
        assert!(t1.elapsed() < Duration::from_millis(350), "app_object_within overran: {:?}", t1.elapsed());

        // Closing with a zero budget aborts immediately without stalling for 1 s.
        let t2 = Instant::now();
        s.close_within(Duration::ZERO).await;
        assert!(t2.elapsed() < Duration::from_millis(100), "close_within(ZERO) stalled: {:?}", t2.elapsed());
    }

    /// Encodes a synthetic `AXPTranslatorResponse` carrying a single `AXPTranslationObject` as `resultData`.
    fn encode_app_object_reply(obj: ObjectRef) -> Vec<u8> {
        use plist::{Dictionary, Uid};
        let mut cls_obj = Dictionary::new();
        cls_obj.insert("$classname".into(), Value::String("AXPTranslationObject".into()));
        cls_obj.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslationObject".into())]));
        let mut cls_resp = Dictionary::new();
        cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
        cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));

        let mut trans = Dictionary::new();
        trans.insert("$class".into(), Value::Uid(Uid::new(4)));
        trans.insert("isApplicationElement".into(), Value::Boolean(obj.is_app));
        trans.insert("objectID".into(), Value::Uid(Uid::new(3)));
        trans.insert("pid".into(), Value::Integer(obj.pid.into()));

        let mut resp = Dictionary::new();
        resp.insert("$class".into(), Value::Uid(Uid::new(5)));
        resp.insert("associatedRequestType".into(), Value::Integer(request::APP_OBJECT.into()));
        resp.insert("notification".into(), Value::Integer(0i64.into()));
        resp.insert("error".into(), Value::Integer(0i64.into()));
        resp.insert("resultData".into(), Value::Uid(Uid::new(2)));

        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(Uid::new(1)));

        let mut archive = Dictionary::new();
        archive.insert("$version".into(), Value::Integer(100_000u64.into()));
        archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        archive.insert("$top".into(), Value::Dictionary(top));
        archive.insert(
            "$objects".into(),
            Value::Array(vec![
                Value::String("$null".into()),
                Value::Dictionary(resp),
                Value::Dictionary(trans),
                Value::Integer(obj.id.into()),
                Value::Dictionary(cls_obj),
                Value::Dictionary(cls_resp),
            ]),
        );
        let mut out = Vec::new();
        Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
        out
    }

    /// P2 regression: (1) after an `app_object` request times out, reusing the session for another `app_object`
    /// abandons the session (`Closed`) instead of delivering the late reply from the previous PID; (2) even on a clean
    /// session, `app_object_within` ignores any stray reply whose `ObjectRef.pid` does not match the requested PID.
    #[tokio::test]
    async fn timed_out_app_object_isolates_late_pid_reply_and_validates_target_pid() {
        // 1. Timeout on PID 11, then reuse for PID 22 while server replies [PID 11, PID 22]: must isolate as Closed.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            let mut pending = Vec::new();
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let Some(Obj::Data(inner)) = f.first_arg() else { continue };
                        let Ok(req) = archive::decode(&inner) else { continue };
                        if req.field("requestType").and_then(Obj::as_int) != Some(request::APP_OBJECT as i128) {
                            continue;
                        }
                        let pid =
                            req.field("parameters").and_then(|p| p.field("pid")).and_then(Obj::as_int).unwrap_or(0)
                                as i64;
                        pending.push(pid);
                        if pending.len() == 2 {
                            for p in pending.drain(..) {
                                let body = encode_app_object_reply(ObjectRef { pid: p, id: p as u64, is_app: true });
                                let msg = dtx::invocation(
                                    next_id,
                                    "processDataFromRemoteDevice:",
                                    vec![archive::encode_data(&body)],
                                    false,
                                );
                                next_id += 1;
                                if send(&mut w, &msg).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        assert!(matches!(s.app_object_within(11, Duration::from_millis(60)).await, Err(AxError::Timeout(_))));
        let err = s.app_object_within(22, Duration::from_millis(500)).await.unwrap_err();
        assert!(matches!(err, AxError::Closed), "tainted session must isolate late APP_OBJECT replies: {err:?}");
        assert!(s.is_closed());
        server.abort();

        // 2. Clean session where server emits a mismatched PID 11 before PID 22: only PID 22 is accepted.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server2 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        for p in [11i64, 22] {
                            let body = encode_app_object_reply(ObjectRef { pid: p, id: p as u64 * 10, is_app: true });
                            let msg = dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            if send(&mut w, &msg).await.is_err() {
                                return;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let s2 = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let got = s2.app_object_within(22, Duration::from_secs(1)).await.unwrap();
        assert_eq!(got, ObjectRef { pid: 22, id: 220, is_app: true });
        server2.abort();
    }

    /// P2 regression: on a clean (untainted) session, an explicit empty/null `APP_OBJECT` reply with `error == 0`
    /// must return `AxError::Protocol` immediately instead of stalling for the full 2 s `REQUEST_TIMEOUT`.
    #[tokio::test]
    async fn empty_app_object_reply_returns_protocol_error_immediately() {
        use plist::{Dictionary, Uid};
        let encode_null_app_object = || {
            let mut cls_resp = Dictionary::new();
            cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
            cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));
            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(Uid::new(2)));
            resp.insert("associatedRequestType".into(), Value::Integer(request::APP_OBJECT.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(0i64.into()));
            resp.insert("resultData".into(), Value::Uid(Uid::new(0)));
            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Uid(Uid::new(1)));
            let mut archive = Dictionary::new();
            archive.insert("$version".into(), Value::Integer(100_000u64.into()));
            archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            archive.insert("$top".into(), Value::Dictionary(top));
            archive.insert(
                "$objects".into(),
                Value::Array(vec![Value::String("$null".into()), Value::Dictionary(resp), Value::Dictionary(cls_resp)]),
            );
            let mut out = Vec::new();
            Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
            out
        };

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let body = encode_null_app_object();
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        next_id += 1;
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let t0 = Instant::now();
        let err = s.app_object_within(99, Duration::from_secs(2)).await.unwrap_err();
        let elapsed = t0.elapsed();
        assert!(matches!(err, AxError::Protocol(ref m) if m.contains("99")), "expected Protocol error, got {err:?}");
        assert!(elapsed < Duration::from_millis(300), "empty APP_OBJECT reply stalled for {elapsed:?}");
        assert!(!s.is_closed(), "clean protocol error must keep session open");
        server.abort();
    }

    /// P3 regression: when `APP_OBJECT` for PID 99 returns a non-zero translator error code (e.g. `error = 7`),
    /// `app_object_within` must preserve both the target PID (`99`) and the original error code (`7`) in the returned
    /// `AxError::Protocol` message.
    #[tokio::test]
    async fn nonzero_app_object_error_includes_target_pid_and_error_code() {
        use plist::{Dictionary, Uid};
        let encode_err_app_object = |code: i64| {
            let mut cls_resp = Dictionary::new();
            cls_resp.insert("$classname".into(), Value::String("AXPTranslatorResponse".into()));
            cls_resp.insert("$classes".into(), Value::Array(vec![Value::String("AXPTranslatorResponse".into())]));
            let mut resp = Dictionary::new();
            resp.insert("$class".into(), Value::Uid(Uid::new(2)));
            resp.insert("associatedRequestType".into(), Value::Integer(request::APP_OBJECT.into()));
            resp.insert("notification".into(), Value::Integer(0i64.into()));
            resp.insert("error".into(), Value::Integer(code.into()));
            resp.insert("resultData".into(), Value::Uid(Uid::new(0)));
            let mut top = Dictionary::new();
            top.insert("root".into(), Value::Uid(Uid::new(1)));
            let mut archive = Dictionary::new();
            archive.insert("$version".into(), Value::Integer(100_000u64.into()));
            archive.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
            archive.insert("$top".into(), Value::Dictionary(top));
            archive.insert(
                "$objects".into(),
                Value::Array(vec![Value::String("$null".into()), Value::Dictionary(resp), Value::Dictionary(cls_resp)]),
            );
            let mut out = Vec::new();
            Value::Dictionary(archive).to_writer_binary(&mut out).unwrap();
            out
        };

        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let body = encode_err_app_object(7);
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        next_id += 1;
                        if send(&mut w, &msg).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });

        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = s.app_object_within(99, Duration::from_secs(2)).await.unwrap_err();
        match err {
            AxError::Protocol(msg) => {
                assert!(msg.contains("99"), "error must mention target PID 99: {msg}");
                assert!(msg.contains("error 7"), "error must preserve original code 7: {msg}");
            }
            other => panic!("expected AxError::Protocol, got {other:?}"),
        }
        server.abort();
    }

    #[tokio::test]
    async fn timeout_detail_reports_all_four_request_phases_without_screen_text() {
        assert_eq!(TimeoutOp::from_request_type(request::APP_OBJECT).to_string(), "app_object");
        assert_eq!(TimeoutOp::from_request_type(request::ATTRIBUTE).to_string(), "attribute");
        assert_eq!(TimeoutOp::from_request_type(request::FRONTMOST_APP).to_string(), "frontmost_app");
        assert_eq!(TimeoutOp::from_request_type(request::ATTRIBUTES).to_string(), "attributes");
        assert_eq!(TimeoutOp::from_request_type(request::TREE_DUMP).to_string(), "tree_dump");
        assert_eq!(TimeoutOp::from_request_type(99).to_string(), "request(99)");

        // 1. Lock phase & Budget phase on an idle connected session.
        let (_keep, rx) = tokio::sync::oneshot::channel();
        let s = phone(rx).await;
        {
            let _held = s.requests.lock().await;
            let err = s.frontmost_app_within(Duration::from_millis(60)).await.unwrap_err();
            match err {
                AxError::Timeout(d) => {
                    assert_eq!(d.op, TimeoutOp::FrontmostApp);
                    assert_eq!(d.phase, TimeoutPhase::Lock);
                    assert_eq!(d.budget, Duration::from_millis(60));
                    assert!(d.waited >= Duration::from_millis(45), "{d:?}");
                    assert_eq!(d.skipped_replies, 0);
                    assert!(d.since_last_frame.is_some(), "{d:?}");
                    let text = d.to_string();
                    assert!(text.contains("frontmost_app [phase=lock,"), "{text}");
                    assert!(!text.contains("skipped="), "{text}");
                    assert!(!text.contains("last_frame=none"), "{text}");
                }
                other => panic!("expected Lock Timeout, got {other:?}"),
            }
        }
        let err = s.frontmost_app_within(Duration::ZERO).await.unwrap_err();
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::FrontmostApp);
                assert_eq!(d.phase, TimeoutPhase::Budget);
                assert_eq!(d.budget, Duration::ZERO);
                assert_eq!(d.skipped_replies, 0);
                assert!(d.to_string().contains("frontmost_app [phase=budget,"), "{d}");
            }
            other => panic!("expected Budget Timeout, got {other:?}"),
        }

        // 2. Write phase: backpressured stream with budget < WRITE_TIMEOUT must still return Io(TimedOut)
        //    (never AxError::Timeout) and abandon the half-written session.
        let (ours, theirs) = tokio::io::duplex(64);
        let (park_tx, park_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("clientNeedsAccessibility:") => break,
                    _ => {}
                }
            }
            // Stop reading while keeping the peer handle open so the 64-byte duplex stalls the next write.
            let _ = park_rx.await;
        });
        let stalled = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = stalled.frontmost_app_within(Duration::from_millis(80)).await.unwrap_err();
        match err {
            AxError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut, "{io:?}");
                let msg = io.to_string();
                assert!(msg.contains("writing frontmost_app [phase=write,"), "{msg}");
                assert!(msg.contains("waited="), "{msg}");
                assert!(msg.contains("session="), "{msg}");
                assert!(msg.contains("last_frame="), "{msg}");
            }
            other => panic!("expected write-stalled Io(TimedOut), got {other:?}"),
        }
        assert!(stalled.is_closed(), "stalled write must abandon the session");
        drop(park_tx);
        server.abort();

        // 3. Reply phase: counts skipped non-matching replies and never leaks screen text from skipped payloads.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        for id in [1u64, 2] {
                            let body = archive::encode_attr_response(
                                ObjectRef { pid: 10, id, is_app: false },
                                0,
                                Some("SECRET_SCREEN_TEXT_42"),
                                &[],
                            );
                            let msg = dtx::invocation(
                                next_id,
                                "processDataFromRemoteDevice:",
                                vec![archive::encode_data(&body)],
                                false,
                            );
                            next_id += 1;
                            let _ = send(&mut w, &msg).await;
                        }
                    }
                    _ => {}
                }
            }
        });
        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        // Wait briefly after handshake so incoming stray replies in `read_loop` demonstrably advance `last_frame`.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let err = s.frontmost_app_within(Duration::from_millis(120)).await.unwrap_err();
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::FrontmostApp);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert_eq!(d.budget, Duration::from_millis(120));
                assert!(d.waited >= Duration::from_millis(90), "{d:?}");
                assert_eq!(d.skipped_replies, 2);
                assert!(d.session_age >= d.waited + Duration::from_millis(45), "{d:?}");
                let since_last = d.since_last_frame.expect("stray replies must update last_frame");
                assert!(
                    since_last + Duration::from_millis(30) < d.session_age,
                    "read_loop must advance last_frame after connect: {d:?}"
                );
                let text = d.to_string();
                assert!(text.contains("frontmost_app [phase=reply,"), "{text}");
                assert!(text.contains("skipped=2"), "{text}");
                assert!(!text.contains("SECRET_SCREEN_TEXT_42"), "must never log screen text: {text}");
            }
            other => panic!("expected Reply Timeout, got {other:?}"),
        }
        assert!(!s.is_closed(), "clean write + reply timeout keeps session open");
        server.abort();
    }

    #[tokio::test]
    async fn connect_timeout_reports_handshake_phase_and_last_frame() {
        // 1. Silent peer: handshake writes fit in 1 MiB duplex and time out waiting for deviceAPIVersion reply.
        let (ours, _theirs) = tokio::io::duplex(1 << 20);
        let err = match Session::connect(ours, Duration::from_millis(80)).await {
            Ok(_) => panic!("expected handshake timeout"),
            Err(e) => e,
        };
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::DeviceApiVersion);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert_eq!(d.since_last_frame, None);
                let text = d.to_string();
                assert!(text.contains("deviceAPIVersion [phase=reply,"), "{text}");
                assert!(text.contains("last_frame=none"), "{text}");
            }
            other => panic!("expected DeviceApiVersion Reply Timeout, got {other:?}"),
        }

        // 2. Peer sends hostAPIVersion (updating last_frame) then never replies to deviceAPIVersion.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            if dtx::read_frame(&mut r).await.is_ok() {
                let ask = dtx::invocation(50, "hostAPIVersion", Vec::new(), true);
                let _ = send(&mut w, &ask).await;
                let _ = dtx::read_frame(&mut r).await;
                std::future::pending::<()>().await;
            }
        });
        let err = match Session::connect(ours, Duration::from_millis(120)).await {
            Ok(_) => panic!("expected handshake timeout after hostAPIVersion"),
            Err(e) => e,
        };
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::DeviceApiVersion);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert!(d.since_last_frame.is_some(), "{d:?}");
                assert!(!d.to_string().contains("last_frame=none"), "{d}");
            }
            other => panic!("expected DeviceApiVersion Reply Timeout, got {other:?}"),
        }
        server.abort();

        // 3. Backpressured peer during handshake: write stall returns Io(TimedOut), not AxError::Timeout.
        let (ours, _theirs) = tokio::io::duplex(64);
        let err = match Session::connect(ours, Duration::from_millis(80)).await {
            Ok(_) => panic!("expected handshake write stall"),
            Err(e) => e,
        };
        match err {
            AxError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut, "{io:?}");
                assert!(io.to_string().contains("writing deviceAPIVersion [phase=write,"), "{io}");
            }
            other => panic!("expected handshake write-stalled Io(TimedOut), got {other:?}"),
        }

        // 4. Peer answers `deviceAPIVersion` and then stops reading so the final `clientNeedsAccessibility:` write
        //    stalls: `Session::connect` must bound that final write to `wait` and return `Io(TimedOut)` promptly.
        let (ours, theirs) = tokio::io::duplex(64);
        let (park_tx, park_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                if f.selector().as_deref() == Some("deviceAPIVersion") {
                    let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    break;
                }
            }
            let _ = park_rx.await;
        });
        let t0 = Instant::now();
        let err = match Session::connect(ours, Duration::from_millis(80)).await {
            Ok(_) => panic!("expected clientNeedsAccessibility write stall"),
            Err(e) => e,
        };
        let elapsed = t0.elapsed();
        match err {
            AxError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut, "{io:?}");
                let msg = io.to_string();
                assert!(msg.contains("writing deviceAPIVersion [phase=write,"), "{msg}");
                assert!(
                    !msg.contains("last_frame=none"),
                    "deviceAPIVersion reply must be recorded before stall: {msg}"
                );
            }
            other => panic!("expected clientNeedsAccessibility write-stalled Io(TimedOut), got {other:?}"),
        }
        assert!(elapsed < Duration::from_millis(350), "final handshake write overran 80ms budget: {elapsed:?}");
        drop(park_tx);
        server.abort();
    }

    #[tokio::test]
    async fn walk_write_stall_and_attributes_reply_timeout_classify_correctly() {
        let obj = |id: u64| ObjectRef { pid: 10, id, is_app: id == 1 };

        // 1. Empty walk stalled in write with budget < WRITE_TIMEOUT must return Io(TimedOut),
        //    NOT Ok(([], Some(WalkCutoff::Timeout))) which would misclassify as nothing_read / axauditd stuck.
        let (ours, theirs) = tokio::io::duplex(64);
        let (park_tx, park_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("clientNeedsAccessibility:") => break,
                    _ => {}
                }
            }
            let _ = park_rx.await;
        });
        let s = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = s.walk_report(obj(1), 400, Duration::from_millis(80), 0).await.unwrap_err();
        match err {
            AxError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::TimedOut, "{io:?}");
                assert!(io.to_string().contains("writing attributes [phase=write,"), "{io}");
            }
            other => panic!("expected empty walk write stall to return Io(TimedOut), got {other:?}"),
        }
        assert!(s.is_closed(), "stalled write must abandon the session");
        drop(park_tx);
        server.abort();

        // 2. Non-empty walk (root already parsed) stalled on child batch write with budget < WRITE_TIMEOUT
        //    preserves partial elements with WalkCutoff::Timeout and abandons the half-written session.
        let (ours, theirs) = tokio::io::duplex(64);
        let (park_tx2, park_rx2) = tokio::sync::oneshot::channel::<()>();
        let server2 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        let body = archive::encode_attr_response(obj(1), 0, Some("root"), &[obj(2), obj(3)]);
                        let msg = dtx::invocation(
                            100,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&body)],
                            false,
                        );
                        let _ = send(&mut w, &msg).await;
                        break;
                    }
                    _ => {}
                }
            }
            let _ = park_rx2.await;
        });
        let s2 = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let (els, cutoff) = s2.walk_report(obj(1), 400, Duration::from_millis(120), 0).await.unwrap();
        assert_eq!(els.len(), 1, "root element must be preserved on partial walk write timeout");
        assert_eq!(cutoff, Some(WalkCutoff::Timeout));
        assert!(s2.is_closed(), "aborted child batch write must abandon the session");
        drop(park_tx2);
        server2.abort();

        // 3. Attributes batch reply timeout (budget > REQUEST_TIMEOUT): reports TimeoutOp::Attributes + Reply + skipped.
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let server3 = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(theirs);
            let mut next_id = 100u32;
            while let Ok(f) = dtx::read_frame(&mut r).await {
                match f.selector().as_deref() {
                    Some("deviceAPIVersion") => {
                        let _ = send(&mut w, &dtx::reply(&f, Some(Value::Integer(7u64.into())))).await;
                    }
                    Some("processDataFromHost:") => {
                        // Send one non-matching APP_OBJECT reply, then leave ATTRIBUTES unanswered.
                        let stray = encode_app_object_reply(obj(1));
                        let msg = dtx::invocation(
                            next_id,
                            "processDataFromRemoteDevice:",
                            vec![archive::encode_data(&stray)],
                            false,
                        );
                        next_id += 1;
                        let _ = send(&mut w, &msg).await;
                    }
                    _ => {}
                }
            }
        });
        let s3 = Session::connect(ours, Duration::from_secs(2)).await.unwrap();
        let err = s3.walk_report(obj(1), 400, REQUEST_TIMEOUT + Duration::from_millis(600), 0).await.unwrap_err();
        match err {
            AxError::Timeout(d) => {
                assert_eq!(d.op, TimeoutOp::Attributes);
                assert_eq!(d.phase, TimeoutPhase::Reply);
                assert_eq!(d.skipped_replies, 1);
                assert!(d.waited >= REQUEST_TIMEOUT - Duration::from_millis(50), "{d:?}");
                assert!(d.since_last_frame.is_some(), "{d:?}");
                let text = d.to_string();
                assert!(text.contains("attributes [phase=reply,"), "{text}");
                assert!(text.contains("skipped=1"), "{text}");
            }
            other => panic!("expected Attributes Reply Timeout, got {other:?}"),
        }
        assert!(s3.is_closed(), "batch attributes reply timeout must abandon the session");
        server3.abort();
    }
}
