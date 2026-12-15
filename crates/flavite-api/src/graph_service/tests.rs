
use super::worker::BufferDebounce;
use super::*;
fn wait(service: &GraphService, predicate: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(
            std::time::Instant::now() < deadline,
            "service did not settle: {:?}",
            service.status()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn panicked_feed_restarts_three_times_then_requires_explicit_retry() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph.sqlite");
    drop(flavite_index::open_or_init(&db).unwrap());
    let service = GraphService::start(db);
    wait(&service, || service.frame().is_some());
    for failures in 1..=4 {
        service.hints.send(Directive::Panic).unwrap();
        wait(&service, || {
            service.metrics().bridge_errors_total >= failures
        });
        if failures <= 3 {
            wait(&service, || {
                service.metrics().worker_restarts_total >= failures
                    && service.status() == GraphServiceStatus::Live
            });
        }
    }
    assert_eq!(service.metrics().worker_restarts_total, 3);
    assert!(matches!(
        service.status(),
        GraphServiceStatus::Failed { .. }
    ));
    service.relayout();
    wait(&service, || {
        service.metrics().worker_restarts_total == 4 && service.status() == GraphServiceStatus::Live
    });
    service.shutdown();
}

// ----- RFC-0005 S6: the trailing-edge debounce policy (§4.4/FR-4) -----
//
// Pure `Instant` arithmetic lets every schedule below be asserted on a
// simulated timeline — no wall-clock sleeps, no racing the service.

const WINDOW: Duration = GRAPH_BUFFER_DEBOUNCE;

fn at(base: std::time::Instant, millis: u64) -> std::time::Instant {
    base + Duration::from_millis(millis)
}

#[test]
fn burst_of_stamp_wakes_collapses_into_one_fire_at_last_change_plus_window() {
    // The §S6 case: ten stamp changes in 20 ms produce exactly ONE
    // deadline fire — at the LAST change plus 150 ms — and the fire is
    // consumed once (no refire over the identical stamp).
    let base = std::time::Instant::now();
    let mut debounce = BufferDebounce::new(WINDOW);
    for step in 0..10u64 {
        let wake = at(base, 2 * step);
        debounce.note(wake);
        assert!(!debounce.due_at(wake), "a wake never fires mid-burst");
    }
    let last = at(base, 18);
    assert!(
        !debounce.due_at(last + Duration::from_millis(149)),
        "one millisecond short of the window"
    );
    assert!(
        debounce.due_at(last + Duration::from_millis(150)),
        "fires at last change + one window"
    );
    debounce.cancel();
    assert!(!debounce.pending(), "the fire's pump consumed the window");
    assert!(!debounce.due_at(at(base, 60_000)), "no phantom refire");
}

#[test]
fn deadline_moves_with_every_wake_trailing_edge_never_leading() {
    // §4.4: "further changes within the window move the deadline".
    let base = std::time::Instant::now();
    let mut debounce = BufferDebounce::new(WINDOW);
    debounce.note(base);
    assert!(
        debounce.due_at(base + WINDOW),
        "an idle burst would fire at +window"
    );
    let second = at(base, 100);
    debounce.note(second);
    // The naive leading-edge instant is now INSIDE the moved window.
    assert!(
        !debounce.due_at(base + WINDOW),
        "a trailing-edge policy never fires on the first change's clock"
    );
    assert!(
        debounce.due_at(second + WINDOW),
        "the deadline rides the LAST change"
    );
}

#[test]
fn an_index_pump_clears_the_pending_window_immediately() {
    // §4.4: index-delta rebuilds are never debounced — the wake pumps
    // now, reads the fresh stamp, and consumes the scheduled fire.
    let base = std::time::Instant::now();
    let mut debounce = BufferDebounce::new(WINDOW);
    debounce.note(base);
    debounce.cancel();
    assert!(!debounce.pending());
    assert!(
        !debounce.due_at(at(base, 150)),
        "the fire was subsumed, not delayed"
    );
}

#[test]
fn continuous_keystroke_stream_starves_the_fire_only_to_the_sweep_bound() {
    // §4.4's accepted tradeoff, simulated over a 6 s timeline: keystrokes
    // every 149 ms forever — the deadline never elapses between wakes,
    // so rebuilds happen only at sweep passes, which bounds the
    // staleness at one interval (5 s).
    let base = std::time::Instant::now();
    let mut debounce = BufferDebounce::new(WINDOW);
    let mut next_sweep = base;
    let mut rebuilds: Vec<std::time::Instant> = Vec::new();
    for step in 0..43u64 {
        // 43 keystrokes * 149 ms ≈ 6.4 s.
        let keystroke = at(base, 149 * step);
        while next_sweep <= keystroke {
            // The sweep forces a pump; it reads the fresh stamp and
            // consumes the pending window.
            rebuilds.push(next_sweep);
            debounce.cancel();
            next_sweep += GRAPH_SWEEP_INTERVAL;
        }
        debounce.note(keystroke);
        assert!(
            !debounce.due_at(keystroke),
            "149 ms cadence inside a 150 ms window never lets the fire elapse"
        );
    }
    assert!(!rebuilds.is_empty(), "the sweep must bound the starvation");
    let mut previous = base;
    for rebuild in &rebuilds {
        assert!(
            *rebuild - previous <= GRAPH_SWEEP_INTERVAL + Duration::from_millis(1),
            "rebuild gap {rebuild:?} exceeded the sweep bound from {previous:?}"
        );
        previous = *rebuild;
    }
    assert!(
        rebuilds.len() >= 2,
        "a 6 s stream crosses at least two sweep passes"
    );
}

#[test]
fn select_timeout_is_the_sooner_of_the_two_deadlines() {
    let base = std::time::Instant::now();
    let sweep_at = at(base, 5_000);
    let mut debounce = BufferDebounce::new(WINDOW);
    assert_eq!(
        debounce.timeout_at(base, sweep_at),
        Duration::from_millis(5_000)
    );
    debounce.note(at(base, 40));
    // A pending window dominates: the select must wake for the fire.
    assert_eq!(
        debounce.timeout_at(base, sweep_at),
        Duration::from_millis(190)
    );
    // Past-due arithmetic clamps to zero (wake immediately, force).
    let late = at(base, 9_000);
    assert_eq!(
        debounce.timeout_at(late, late - Duration::from_secs(4)),
        Duration::ZERO
    );
}
