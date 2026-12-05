//! The `Trace` capability: nothing reported while nothing observes;
//! emits, listeners heard with their outcomes, asks paired with their
//! drains, queued local listeners; the gate back to zero when the guard
//! drops; a sink never hears itself.

use std::sync::{Arc, Mutex};
use std::thread;

use bus_kernel::bus_contract::Bus;
use bus_kernel::trace::CONTRACT;
use bus_kernel::{
    BusDefer, BusTrace, FailureKind, HookError, Kernel, ListenOpts, Outcome, Point, PointId,
    PointKind, TraceEvent, Traced, offers,
};

struct Trail;
impl Point for Trail {
    const ID: PointId = PointId::new("test.trail");
    type Input = ();
    type Value = Vec<String>;
}

struct Ask;
impl Point for Ask {
    const ID: PointId = PointId::new("test.ask");
    type Input = ();
    type Value = Vec<String>;
    const KIND: PointKind = PointKind::Request;
}

type Seen = Arc<Mutex<Vec<TraceEvent>>>;

/// A sink keeping every event, and its guard.
fn observe(k: &Kernel) -> (Seen, bus_kernel::Observing) {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let trace = BusTrace::trace(k).expect("the kernel offers Trace");
    let guard = trace.observe(move |e| s.lock().unwrap().push(e.clone()));
    (seen, guard)
}

fn what(seen: &Seen) -> Vec<Traced> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|e| e.what.clone())
        .collect()
}

/// Two listeners of `Trail`: one says "ok", one fails.
fn two_listeners(k: &Kernel) {
    k.listen::<Trail>("t.ok", ListenOpts::new().owner("me"), |_, v| {
        v.push("ok".into());
        Ok(())
    })
    .unwrap();
    k.listen::<Trail>("t.fails", ListenOpts::new().owner("them"), |_, _| {
        Err(HookError::failed("broken"))
    })
    .unwrap();
}

#[test]
fn the_kernel_offers_trace() {
    let k = Kernel::new();
    assert!(offers(&k, &CONTRACT));
    let bus: &dyn Bus = &k;
    assert_eq!(bus.trace().map(|t| t.observers()), Some(0));
}

#[test]
fn nothing_is_reported_without_an_observer() {
    let k = Kernel::new();
    two_listeners(&k);
    let (seen, guard) = observe(&k);
    drop(guard);
    k.alter::<Trail>((), Vec::new());
    k.ask::<Ask>((), Vec::new());
    k.drain();
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(BusTrace::trace(&k).unwrap().observers(), 0);
}

#[test]
fn an_emit_reports_its_start_each_listener_heard_and_its_end() {
    let k = Kernel::new();
    two_listeners(&k);
    let (seen, _guard) = observe(&k);
    let out = k.alter::<Trail>((), Vec::new());
    assert_eq!(out.value, vec!["ok".to_string()]);
    let got = what(&seen);
    assert_eq!(got.len(), 4, "{got:?}");
    assert!(matches!(
        got[0],
        Traced::Emit {
            point: "test.trail",
            kind: PointKind::Alter,
            ask: None,
            queued: false
        }
    ));
    match &got[1] {
        Traced::Heard {
            point,
            listener,
            owner,
            outcome,
            threaded,
            local,
            ..
        } => {
            assert_eq!((*point, listener.as_str()), ("test.trail", "t.ok"));
            assert_eq!(owner.as_deref(), Some("me"));
            assert_eq!(outcome, &Outcome::Ok);
            assert!(!threaded && !local);
        }
        other => panic!("{other:?}"),
    }
    match &got[2] {
        Traced::Heard {
            listener,
            owner,
            outcome,
            ..
        } => {
            assert_eq!(listener, "t.fails");
            assert_eq!(owner.as_deref(), Some("them"));
            assert_eq!(
                outcome,
                &Outcome::Failed(FailureKind::Error("broken".into()))
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        got[3],
        Traced::Emitted {
            point: "test.trail",
            ran: 2,
            failures: 1,
            refused: false,
            ..
        }
    ));
    // Capture numbers grow, times do not go back.
    let events = seen.lock().unwrap();
    assert!(events.windows(2).all(|w| w[0].capture < w[1].capture));
    assert!(events.windows(2).all(|w| w[0].at <= w[1].at));
    assert!(events.iter().all(|e| e.thread == thread::current().id()));
}

#[test]
fn a_collect_emit_is_reported_too() {
    let k = Kernel::new();
    two_listeners(&k);
    let (seen, _guard) = observe(&k);
    k.collect::<Trail>(());
    let got = what(&seen);
    assert!(matches!(
        got.first(),
        Some(Traced::Emit {
            point: "test.trail",
            ..
        })
    ));
    assert!(matches!(
        got.last(),
        Some(Traced::Emitted {
            ran: 2,
            failures: 1,
            ..
        })
    ));
}

#[test]
fn an_ask_is_paired_with_its_drain() {
    let k = Kernel::new();
    k.listen::<Ask>("a.yes", ListenOpts::new(), |_, v| {
        v.push("yes".into());
        Ok(())
    })
    .unwrap();
    k.listen::<Ask>("a.no", ListenOpts::new(), |_, _| {
        Err(HookError::refuse("not now"))
    })
    .unwrap();
    let (seen, _guard) = observe(&k);
    let n = k.ask::<Ask>((), Vec::new());
    assert!(matches!(what(&seen)[..], [Traced::Asked { point: "test.ask", ask }] if ask == n));
    let runs = BusDefer::defer(&k).unwrap().drain();
    assert_eq!(runs[0].ask, Some(n));
    let got = what(&seen);
    assert!(
        matches!(got[1], Traced::Emit { point: "test.ask", kind: PointKind::Request, ask: Some(a), .. } if a == n),
        "{got:?}"
    );
    assert!(
        matches!(&got[3], Traced::Heard { listener, outcome: Outcome::Refused(r), .. }
        if listener == "a.no" && r == "not now")
    );
    assert!(matches!(got[4], Traced::Emitted { refused: true, .. }));
    match &got[5] {
        Traced::Drained {
            point,
            ask,
            ran,
            refused,
            ..
        } => {
            assert_eq!((*point, *ask), ("test.ask", n));
            assert_eq!(ran, &["a.yes".to_string(), "a.no".to_string()]);
            assert!(*refused);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_local_listener_is_passed_on_then_heard_on_its_thread() {
    let k = Arc::new(Kernel::new());
    k.listen_local::<Trail>("t.local", ListenOpts::new(), |_, v| {
        v.push("here".into());
        Ok(())
    })
    .unwrap();
    let (seen, _guard) = observe(&k);
    let other = k.clone();
    thread::spawn(move || {
        other.alter::<Trail>((), Vec::new());
    })
    .join()
    .unwrap();
    assert!(what(&seen).iter().any(|w| matches!(w,
        Traced::Heard { listener, outcome: Outcome::Deferred, local: true, .. } if listener == "t.local")));
    seen.lock().unwrap().clear();
    k.run_pending();
    let got = what(&seen);
    assert!(
        matches!(got[0], Traced::Emit { queued: true, .. }),
        "{got:?}"
    );
    assert!(matches!(
        &got[1],
        Traced::Heard {
            outcome: Outcome::Ok,
            local: true,
            ..
        }
    ));
    assert!(matches!(got[2], Traced::Emitted { ran: 1, .. }));
}

#[test]
fn the_gate_counts_observers_and_goes_back_to_zero() {
    let k = Kernel::new();
    let trace = BusTrace::trace(&k).unwrap();
    let a = trace.observe(|_| {});
    let b = trace.observe(|_| {});
    assert_eq!(trace.observers(), 2);
    drop(a);
    assert_eq!(trace.observers(), 1);
    drop(b);
    assert_eq!(trace.observers(), 0);
}

#[test]
fn a_sink_that_emits_never_hears_itself_and_one_that_panics_is_ignored() {
    let k = Arc::new(Kernel::new());
    two_listeners(&k);
    let inner = k.clone();
    let count = Arc::new(Mutex::new(0usize));
    let c = count.clone();
    let trace = BusTrace::trace(&*k).unwrap();
    let _emits = trace.observe(move |e| {
        *c.lock().unwrap() += 1;
        if matches!(e.what, Traced::Emit { .. }) {
            inner.collect::<Trail>(());
        }
    });
    let _panics = trace.observe(|_| panic!("a broken sink"));
    let out = k.alter::<Trail>((), Vec::new());
    assert_eq!(out.value, vec!["ok".to_string()]);
    assert_eq!(*count.lock().unwrap(), 4);
}
