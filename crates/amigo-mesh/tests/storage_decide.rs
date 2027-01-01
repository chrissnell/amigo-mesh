//! One test for each row of the two tables, then rules that hold for every combination.

use amigo_mesh::storage::decide::{
    Contents, CoreArea, Decision, Event, Kind, Read, Replacement, Stores, decide,
};

const USED: Stores = Stores {
    core_a: Contents::Used,
    core_b: Contents::Used,
    last_known_good: Contents::Used,
};
const LAST_KNOWN_GOOD: [Kind; 4] = [Kind::Settings, Kind::Access, Kind::Regions, Kind::Channels];

type Value = &'static str;

fn is(value: Value, rev: u32) -> Read<Value> {
    Read::Found { value, rev }
}

/// For a record where the third copy does not matter.
fn pair(a: Read<Value>, b: Read<Value>) -> Decision<Value> {
    decide(Kind::Identity, USED, a, b, Read::Empty)
}

fn neither(kind: Kind) -> Vec<Decision<Value>> {
    let missing = [Read::Empty, Read::Corrupt];
    let pairs = missing.into_iter().flat_map(|a| missing.map(|b| (a, b)));
    pairs
        .map(|(a, b)| decide(kind, USED, a, b, Read::Empty))
        .collect()
}

fn assert_replaced(kind: Kind, with: Replacement, event: Option<Event>) {
    for decision in neither(kind) {
        assert_eq!(decision, Decision::Replace { with, event });
    }
}

// ---- Two copies ----

#[test]
fn decision_table_a_failed() {
    let best = |b| pair(Read::Failed, b);
    let some = Some(("b", 3));
    assert_eq!(best(is("b", 3)), Decision::SafeMode { best: some });
    for b in [Read::Empty, Read::Corrupt, Read::Failed] {
        assert_eq!(best(b), Decision::SafeMode { best: None });
    }
}

#[test]
fn decision_table_b_failed() {
    let best = |a| pair(a, Read::Failed);
    let some = Some(("a", 3));
    assert_eq!(best(is("a", 3)), Decision::SafeMode { best: some });
    for a in [Read::Empty, Read::Corrupt] {
        assert_eq!(best(a), Decision::SafeMode { best: None });
    }
}

#[test]
fn decision_table_another_record_failed() {
    for broken in [CoreArea::A, CoreArea::B] {
        let mut stores = USED;
        match broken {
            CoreArea::A => stores.core_a = Contents::Failed,
            CoreArea::B => stores.core_b = Contents::Failed,
        }
        let decision = decide(
            Kind::Settings,
            stores,
            is("old", 3),
            is("new", 9),
            Read::Empty,
        );
        let best = Some(("new", 9));
        assert_eq!(decision, Decision::SafeMode { best });

        let decision = decide(
            Kind::Settings,
            stores,
            Read::Corrupt,
            Read::Corrupt,
            is("last", 2),
        );
        let best = Some(("last", 2));
        assert_eq!(decision, Decision::SafeMode { best });
    }
}

#[test]
fn decision_table_same_rev() {
    let expected = Decision::Use {
        value: "a",
        rev: 7,
        rewrite: None,
        event: None,
    };
    assert_eq!(pair(is("a", 7), is("b", 7)), expected);
}

#[test]
fn decision_table_other_rev() {
    let used = |value, rev, rewrite, event| Decision::Use {
        value,
        rev,
        rewrite: Some(rewrite),
        event,
    };
    // One apart: a power cut between the two writes.
    let (a, b) = (CoreArea::A, CoreArea::B);
    assert_eq!(pair(is("a", 7), is("b", 8)), used("b", 8, a, None));
    assert_eq!(pair(is("a", 8), is("b", 7)), used("a", 8, b, None));
    // More: one copy was damaged.
    let event = |area| Some(Event::CopyRepaired(area));
    assert_eq!(pair(is("a", 6), is("b", 8)), used("b", 8, a, event(a)));
    assert_eq!(
        pair(is("a", u32::MAX), is("b", 0)),
        used("a", u32::MAX, b, event(b))
    );
}

#[test]
fn decision_table_only_a_found() {
    for b in [Read::Empty, Read::Corrupt] {
        let expected = Decision::Use {
            value: "a",
            rev: 7,
            rewrite: Some(CoreArea::B),
            event: Some(Event::CopyRepaired(CoreArea::B)),
        };
        assert_eq!(pair(is("a", 7), b), expected);
    }
}

#[test]
fn decision_table_only_b_found() {
    for a in [Read::Empty, Read::Corrupt] {
        let expected = Decision::Use {
            value: "b",
            rev: 7,
            rewrite: Some(CoreArea::A),
            event: Some(Event::CopyRepaired(CoreArea::A)),
        };
        assert_eq!(pair(a, is("b", 7)), expected);
    }
}

// ---- Neither copy found ----

#[test]
fn decision_table_all_blank_is_first_start() {
    for kind in Kind::ALL {
        let decision = decide::<Value>(kind, Stores::BLANK, Read::Empty, Read::Empty, Read::Empty);
        assert_eq!(decision, Decision::FirstStart);
        assert_eq!(decision.event(), None);
    }
}

#[test]
fn decision_table_settings_use_last_known_good() {
    let blank_core = Stores {
        last_known_good: Contents::Used,
        ..Stores::BLANK
    };
    for kind in LAST_KNOWN_GOOD {
        for (stores, missing) in [(USED, Read::Corrupt), (blank_core, Read::Empty)] {
            let decision = decide(kind, stores, missing, missing, is("last", 4));
            let expected = Decision::Restore {
                value: "last",
                rev: 4,
                event: Event::LastKnownGoodUsed,
            };
            assert_eq!(decision, expected);
        }
    }
}

#[test]
fn decision_table_settings_lost_everywhere() {
    for kind in LAST_KNOWN_GOOD {
        let with = Replacement::DefaultsWithoutLogin;
        assert_replaced(kind, with, Some(Event::Lost(kind)));
    }
}

#[test]
fn decision_table_identity() {
    let event = Some(Event::Lost(Kind::Identity));
    assert_replaced(Kind::Identity, Replacement::NewIdentity, event);
}

#[test]
fn decision_table_signers() {
    let event = Some(Event::Lost(Kind::Signers));
    assert_replaced(Kind::Signers, Replacement::NoSigners, event);
}

#[test]
fn decision_table_clock_mark() {
    let event = Some(Event::Lost(Kind::ClockMark));
    assert_replaced(Kind::ClockMark, Replacement::EstimatedClock, event);
}

#[test]
fn decision_table_client() {
    assert_replaced(Kind::Client, Replacement::NoClient, None);
}

#[test]
fn decision_table_replay() {
    let event = Some(Event::Lost(Kind::Replay));
    assert_replaced(Kind::Replay, Replacement::NoTimestamps, event);
}

#[test]
fn decision_table_last_known_good_failed() {
    let stores = Stores {
        last_known_good: Contents::Failed,
        ..USED
    };
    for kind in Kind::ALL {
        let decision = decide::<Value>(kind, stores, Read::Corrupt, Read::Empty, Read::Failed);
        match kind {
            Kind::Client => assert_eq!(decision.event(), None),
            _ => assert_eq!(decision, Decision::SafeMode { best: None }),
        }
        // It does not matter while a core area has the value.
        let decision = decide(kind, stores, is("a", 1), is("b", 1), Read::Failed);
        assert!(matches!(decision, Decision::Use { value: "a", .. }));
    }
}

// ---- Every combination ----

fn every_combination(mut check: impl FnMut(Kind, Stores, [Read<Value>; 3], Decision<Value>)) {
    let contents = [Contents::Blank, Contents::Used, Contents::Failed];
    let reads = |value| {
        let revs = [1, 2, 9].map(|rev| is(value, rev));
        [&revs[..], &[Read::Empty, Read::Corrupt, Read::Failed]].concat()
    };
    for kind in Kind::ALL {
        for core_a in contents {
            for core_b in contents {
                for last_known_good in contents {
                    let stores = Stores {
                        core_a,
                        core_b,
                        last_known_good,
                    };
                    for a in reads("a") {
                        for b in reads("b") {
                            for last in reads("last") {
                                let decision = decide(kind, stores, a, b, last);
                                check(kind, stores, [a, b, last], decision);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn writes(decision: &Decision<Value>) -> bool {
    decision.writes(CoreArea::A) || decision.writes(CoreArea::B)
}

#[test]
fn failed_never_leads_to_a_write() {
    let mut seen = 0;
    every_combination(|_, stores, [a, b, last], decision| {
        let core = [stores.core_a, stores.core_b].contains(&Contents::Failed)
            || [a, b].contains(&Read::Failed);
        if core {
            seen += 1;
            assert!(matches!(decision, Decision::SafeMode { .. }));
            assert!(!writes(&decision));
        }
        // Without the third store, a copy may still be repaired from its twin, but nothing new
        // may be made up.
        if stores.last_known_good == Contents::Failed || last == Read::Failed {
            seen += 1;
            assert!(!writes(&decision) || matches!(decision, Decision::Use { .. }));
        }
    });
    assert!(seen > 10_000);
}

#[test]
fn silent_defaults_need_all_stores_blank() {
    let mut first_starts = 0;
    every_combination(|_, stores, reads, decision| {
        let blank = stores == Stores::BLANK && reads == [Read::Empty; 3];
        assert_eq!(decision == Decision::FirstStart, blank);
        first_starts += u32::from(blank);
        if let Decision::Replace { with, event } = decision {
            assert_eq!(event.is_none(), with == Replacement::NoClient);
        }
    });
    assert_eq!(first_starts, 9);
}

#[test]
fn highest_revision_of_the_core_copies_is_used() {
    every_combination(|_, _, [a, b, _], decision| {
        let rev = |read| match read {
            Read::Found { rev, .. } => Some(rev),
            _ => None,
        };
        let Some(highest) = rev(a).max(rev(b)) else {
            assert!(!matches!(decision, Decision::Use { .. }));
            return;
        };
        match decision {
            Decision::Use { value, rev, .. } => {
                assert_eq!(rev, highest);
                assert!(a == is(value, rev) || b == is(value, rev));
            }
            Decision::SafeMode {
                best: Some((_, rev)),
            } => assert_eq!(rev, highest),
            other => panic!("a good value was not used: {other:?}"),
        }
    });
}
