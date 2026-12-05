//! The trace tap: each emit, each listener heard, each ask and its
//! drain, reported as it happens to the sinks that observe the kernel.
//!
//! Off by default and gated by one counter of observers: with none, an
//! emit costs one relaxed atomic load more, as the timing flag does, and
//! nothing is built or recorded. With one or more, each event goes to
//! every sink, synchronously, on the thread that made it: a sink may read
//! the thread's context (which panel is drawing, which command runs) to
//! tag the event.
//!
//! The tap is a capability of the kernel ([`Trace`], found through
//! [`Bus::capability`] as `dyn Trace`), so an
//! application holding an `Arc<dyn Bus>` reaches it with
//! [`BusTrace::trace`]. Its contract ([`CONTRACT`]) lives here for now:
//! once a second implementation offers it, it moves to a contract crate
//! of its own, as the timings did.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Duration;

use bus_contract::{Bus, Contract, FailureKind, PointKind, capability};
use web_time::Instant;

/// The trace contract: a bus offers it by answering for `dyn Trace` in
/// [`Bus::capability`].
pub const CONTRACT: Contract = Contract::new::<dyn Trace>("trace", "0.1", &[]);

/// Receives each [`TraceEvent`], on the thread that made it.
pub type TraceSink = Arc<dyn Fn(&TraceEvent) + Send + Sync>;

/// A capability of a bus ([`BusTrace::trace`]): every emit, listener run,
/// ask and drain reported to the sinks observing it, as it happens.
///
/// What an implementation promises:
///
/// - With no sink observing, nothing is built or recorded: an emit costs
///   at most a relaxed atomic load more.
/// - Each event goes to every sink observing when it is made, once, on
///   the thread that made it, with a capture number greater than every
///   number given before by the same bus ([`TraceEvent::capture`]).
/// - Events a sink causes on its own thread while it runs (a sink that
///   emits) are not reported: a sink never hears itself.
/// - A sink that panics is ignored; the emit goes on.
/// - Dropping the [`Observing`] guard removes its sink: once the drop
///   returns, the sink is called no more by this thread, and
///   [`Trace::observers`] counts it no more.
pub trait Trace: Send + Sync {
    /// Adds a sink; it observes until the guard is dropped.
    fn add_trace_sink(&self, sink: TraceSink) -> Observing;

    /// How many sinks observe now: zero when the tap is off.
    fn observers(&self) -> usize;
}

impl<'a> dyn Trace + 'a {
    /// Observes the bus with `sink` until the guard is dropped
    /// ([`Trace::add_trace_sink`]).
    pub fn observe(&self, sink: impl Fn(&TraceEvent) + Send + Sync + 'static) -> Observing {
        self.add_trace_sink(Arc::new(sink))
    }
}

/// The trace of a bus, found through its capability lookup.
pub trait BusTrace {
    /// The [`Trace`] capability of this bus; `None` when the bus does not
    /// offer it.
    fn trace(&self) -> Option<&dyn Trace>;
}

impl<B: Bus + ?Sized> BusTrace for B {
    fn trace(&self) -> Option<&dyn Trace> {
        capability::<dyn Trace, B>(self)
    }
}

/// One thing the bus did, as a sink receives it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TraceEvent {
    /// Its number: greater than every number the same bus gave before,
    /// on any thread. Numbers are not contiguous for one sink when it
    /// started observing after others.
    pub capture: u64,
    /// When, since the bus was made (a monotonic clock).
    pub at: Duration,
    /// The thread that made it.
    pub thread: ThreadId,
    /// What happened.
    pub what: Traced,
}

/// What a [`TraceEvent`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Traced {
    /// An emit starts running its listeners on this thread: an alter or
    /// collect emit, a drained ask (`ask`), or the local listeners an
    /// emit on another thread queued for this one (`queued`).
    Emit {
        /// The point.
        point: &'static str,
        /// Its kind.
        kind: PointKind,
        /// The ask it answers, when a drain runs it.
        ask: Option<u64>,
        /// Whether it runs local listeners another thread's emit queued
        /// ([`Bus::run_pending`]).
        queued: bool,
    },
    /// An emit ended ([`Traced::Emit`] before it, on the same thread).
    Emitted {
        /// The point.
        point: &'static str,
        /// Its listeners' times added up, on this thread.
        took: Duration,
        /// How many listeners ran.
        ran: usize,
        /// How many contributions were dropped (failures).
        failures: usize,
        /// Whether a listener refused the request, which stopped it.
        refused: bool,
    },
    /// One listener of an emit, run or passed on.
    Heard {
        /// The point.
        point: &'static str,
        /// The listener's id.
        listener: String,
        /// Its owner.
        owner: Option<String>,
        /// How long it took (for a threaded one, how long the emit
        /// waited); zero when it was passed on.
        took: Duration,
        /// What it answered.
        outcome: Outcome,
        /// Whether it runs on a thread of its own.
        threaded: bool,
        /// Whether it is bound to a thread (a local listener).
        local: bool,
    },
    /// A request asked for the thread's next drain.
    Asked {
        /// The point.
        point: &'static str,
        /// The ask's number.
        ask: u64,
    },
    /// An ask ran, by the thread's drain.
    Drained {
        /// The point.
        point: &'static str,
        /// The ask's number ([`Traced::Asked`]).
        ask: u64,
        /// The listeners that ran, in order.
        ran: Vec<String>,
        /// How many contributions were dropped (failures).
        failures: usize,
        /// Whether a listener refused it.
        refused: bool,
    },
}

/// What a listener answered ([`Traced::Heard`]), before the point's
/// rules judge it: a refusal on a point that is not a request counts as
/// a failure there.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// It returned `Ok` in time: its edit counts.
    Ok,
    /// It refused, with its reason.
    Refused(String),
    /// It failed: an error, a panic, a missed deadline.
    Failed(FailureKind),
    /// It is bound to another thread: queued for that thread's
    /// `run_pending`, where it is heard.
    Deferred,
}

/// Keeps a sink observing a bus ([`Trace::add_trace_sink`]); dropping it
/// removes the sink.
#[must_use = "the sink observes only while the guard lives"]
pub struct Observing {
    tap: Arc<Tap>,
    id: u64,
}

impl fmt::Debug for Observing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Observing").field("id", &self.id).finish()
    }
}

impl Drop for Observing {
    fn drop(&mut self) {
        self.tap.remove(self.id);
    }
}

type Sinks = Arc<[(u64, TraceSink)]>;

thread_local! {
    /// Set while this thread runs a sink: what the sink causes is not
    /// reported.
    static IN_SINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A kernel's tap: the observer count that gates it, the sinks, the
/// capture numbers.
pub(crate) struct Tap {
    observers: AtomicUsize,
    sinks: Mutex<Sinks>,
    next_sink: AtomicU64,
    capture: AtomicU64,
    born: Instant,
}

impl Default for Tap {
    fn default() -> Tap {
        Tap {
            observers: AtomicUsize::new(0),
            sinks: Mutex::new(Arc::new([])),
            next_sink: AtomicU64::new(0),
            capture: AtomicU64::new(0),
            born: Instant::now(),
        }
    }
}

impl fmt::Debug for Tap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tap")
            .field("observers", &self.observers())
            .finish_non_exhaustive()
    }
}

impl Tap {
    /// Whether anything observes: the gate, one relaxed load.
    #[inline]
    pub(crate) fn on(&self) -> bool {
        self.observers.load(Ordering::Relaxed) > 0
    }

    pub(crate) fn observers(&self) -> usize {
        self.observers.load(Ordering::Relaxed)
    }

    pub(crate) fn add(self: &Arc<Tap>, sink: TraceSink) -> Observing {
        let id = self.next_sink.fetch_add(1, Ordering::Relaxed);
        let mut sinks = self.sinks.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next: Vec<(u64, TraceSink)> = sinks.iter().cloned().collect();
        next.push((id, sink));
        *sinks = next.into();
        self.observers.store(sinks.len(), Ordering::Relaxed);
        Observing {
            tap: self.clone(),
            id,
        }
    }

    fn remove(&self, id: u64) {
        let mut sinks = self.sinks.lock().unwrap_or_else(PoisonError::into_inner);
        let next: Vec<(u64, TraceSink)> = sinks.iter().filter(|(i, _)| *i != id).cloned().collect();
        *sinks = next.into();
        self.observers.store(sinks.len(), Ordering::Relaxed);
    }

    /// Reports `what` to every sink, unless this thread is running one.
    /// Called only when [`Tap::on`] said so.
    pub(crate) fn send(&self, what: impl FnOnce() -> Traced) {
        if IN_SINK.with(|s| s.get()) {
            return;
        }
        let sinks = self
            .sinks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if sinks.is_empty() {
            return;
        }
        let event = TraceEvent {
            capture: self.capture.fetch_add(1, Ordering::Relaxed) + 1,
            at: self.born.elapsed(),
            thread: thread::current().id(),
            what: what(),
        };
        IN_SINK.with(|s| s.set(true));
        for (_, sink) in sinks.iter() {
            let _ = catch_unwind(AssertUnwindSafe(|| sink(&event)));
        }
        IN_SINK.with(|s| s.set(false));
    }
}
