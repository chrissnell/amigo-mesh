use amigo_core::config::CodeContact;
use amigo_core::event::{Action, Actions, CommandReply, Delivery, DeliveryBody, Location, Reading};
use amigo_core::limits::{
    MAX_ACTIONS, MAX_COMMAND_REPLY, MAX_TABLE_BYTES, SENSOR_NAME, SENSOR_SETTINGS, SENSOR_VALUE,
};
use amigo_core::{
    ChannelRow, ClientEntry, ClientRole, ContactEntry, ContactFlags, CoreResources, Counters,
    DropReason, InboxRow, LocalOrigin, NeighbourRow, Origin, PendingReply, Permissions, RegionRow,
    ReplySlot, ReplyText, RowStore, RxRow, SeenRow, SentRow, ShortStr, Slot, StoredPassword,
    TimeSource, Trust, TxRow, Uptime,
};
use amigo_proto::build::MAX_DATAGRAM;
use amigo_proto::{NodeType, Position, PublicKey};
use amigo_radio::Instant;

#[test]
fn stale_slot_returns_nothing() {
    let mut store = RowStore::<&str, 2>::new();
    let mut rows = store.rows();
    assert_eq!(rows.get(Slot::new(1, 0)), None, "empty");
    assert_eq!(rows.slot(1), None);

    let first = rows.put(1, "first").unwrap();
    assert_eq!(rows.get(first), Some(&"first"));
    assert_eq!(rows.slot(1), Some(first));

    assert_eq!(rows.take(first), Some("first"));
    assert_eq!(rows.get(first), None);
    assert_eq!(rows.take(first), None);

    let second = rows.put(1, "second").unwrap();
    assert_eq!(rows.get(first), None, "the row is somebody else's now");
    assert_eq!(rows.get_mut(first), None);
    assert_eq!(rows.take(first), None);
    assert_eq!(rows.get(second), Some(&"second"));

    // Without emptying it first.
    let third = rows.put(1, "third").unwrap();
    assert_eq!(rows.get(second), None);
    assert_eq!(rows.get(third), Some(&"third"));
    assert!(rows.iter().eq([(third, &"third")]));

    assert_eq!(rows.put(2, "outside"), None);
    assert_eq!(rows.get(Slot::new(2, 0)), None, "no such row");

    // What the core gives for such a slot.
    assert_eq!(Delivery::EMPTY.body, DeliveryBody::Text(&[]));
    assert_eq!(Delivery::EMPTY.reply, None);
    assert_eq!(CommandReply::EMPTY.text, "");
}

/// The limit that the documentation of [`Slot`] states.
#[test]
fn generations_repeat_after_65_536_uses() {
    let mut store = RowStore::<u8, 1>::new();
    let mut rows = store.rows();
    let first = rows.put(0, 0).unwrap();
    for _ in 1..65_536 {
        let next = rows.put(0, 0).unwrap();
        assert_ne!(next, first);
    }
    assert_eq!(rows.put(0, 0), Some(first));
}

#[test]
fn largest_table_has_a_slot_for_every_row() {
    let mut store = RowStore::<u8, 256>::new();
    let mut rows = store.rows();
    for n in 0..=255 {
        rows.put(n, n).unwrap();
    }
    assert!(rows.iter().all(|(slot, n)| slot.index() == *n));
    assert_eq!(rows.iter().count(), 256);
}

#[test]
fn a_frame_cannot_be_kept() {
    trybuild::TestCases::new().compile_fail("tests/compile_fail/*.rs");
}

#[test]
fn trust_is_ordered() {
    assert!(Trust::Unproven < Trust::ChannelMember);
    assert!(Trust::ChannelMember < Trust::Contact);
    assert!(Trust::Contact < Trust::Signed);
}

#[test]
fn operator_and_time_server_rank_the_same() {
    let rank = TimeSource::rank;
    assert_eq!(rank(TimeSource::Operator), rank(TimeSource::Network));
    assert!(rank(TimeSource::Unknown) < rank(TimeSource::Mesh));
    assert!(rank(TimeSource::Mesh) < rank(TimeSource::Operator));
    assert!(rank(TimeSource::Network) < rank(TimeSource::Gps));
}

/// `src/helpers/ClientACL.h:7`. The upper bits do not count.
#[test]
fn role_is_in_the_low_bits() {
    let roles = [0xFC, 0xFD, 0xFE, 0xFF].map(|bits| Permissions(bits).role());
    assert_eq!(
        roles,
        [
            ClientRole::Guest,
            ClientRole::ReadOnly,
            ClientRole::ReadWrite,
            ClientRole::Admin
        ]
    );
}

#[test]
fn contact_flags_combine() {
    let flags = ContactFlags::FAVOURITE.with(ContactFlags::ADMIN);
    assert!(flags.contains(ContactFlags::ADMIN));
    assert!(!flags.contains(ContactFlags::IN_USE));
    assert_eq!(flags.without(ContactFlags::ADMIN), ContactFlags::FAVOURITE);
}

#[test]
fn code_cannot_set_the_flags_of_the_core() {
    let flags =
        |bits| CodeContact::new("", PublicKey([0; 32]), NodeType::CHAT, ContactFlags(bits)).flags();
    assert_eq!(flags(0xFF), ContactFlags(0x0F));
    assert_eq!(flags(0x05), ContactFlags(0x05));
    for core in [ContactFlags::ADMIN, ContactFlags::IN_USE] {
        assert_eq!(flags(core.0), ContactFlags(0));
    }
}

#[test]
fn local_origins_keep_their_rights() {
    assert_eq!(Origin::from(LocalOrigin::Usb), Origin::Usb);
    assert_eq!(Origin::from(LocalOrigin::Application), Origin::Application);
}

/// One line of `sensor list`, with the first line and what follows it (`CommonCLI.cpp:337`).
#[test]
fn a_sensor_setting_fits_in_a_reply() {
    let line = SENSOR_NAME + "=".len() + SENSOR_VALUE + "\n".len();
    assert!(format!("{SENSOR_SETTINGS} vars\n").len() + line + 16 <= MAX_COMMAND_REPLY);
}

/// The limits are constants beside [`CoreResources`], so a larger row does not compile, also for
/// the chip. This keeps them in step: a smaller row is noticed too.
#[test]
fn row_sizes() {
    let sizes = [
        size_of::<Option<ContactEntry>>(),
        size_of::<Option<ClientEntry>>(),
        size_of::<Option<SeenRow>>(),
        size_of::<Option<TxRow>>(),
        size_of::<Option<RxRow>>(),
        size_of::<Option<InboxRow>>(),
        size_of::<Option<NeighbourRow>>(),
        size_of::<Option<RegionRow>>(),
        size_of::<Option<ChannelRow>>(),
        size_of::<SentRow>(),
    ];
    assert_eq!(sizes, [148, 152, 16, 320, 296, 272, 44, 52, 67, 8]);
    let counts = [200, 32, 512, 16, 8, 4, 50, 32, 16, 64];
    let rows: usize = sizes.iter().zip(counts).map(|(size, n)| size * n).sum();
    let generations = 2 * (200 + 32 + 16 + 8 + 4);
    assert_eq!(rows + generations, 57_200);
    // With what is left: old paths, signers and region data.
    assert_eq!(size_of::<CoreResources>(), MAX_TABLE_BYTES);
    // In a table of its own, so that waiting for an answer holds up no delivery.
    assert_eq!(size_of::<Option<PendingReply>>(), 96);
}

#[test]
fn actions_keep_their_order() {
    let mut actions = Actions::new();
    let action = |n: u8| Action::CommandReply(ReplySlot::new(n, 0));
    for n in 0..16 {
        actions.push(action(n));
    }
    assert_eq!(actions.room(), 0);
    assert!(actions.iter().eq((0..16).map(action)));
    actions.clear();
    assert_eq!(actions.room(), MAX_ACTIONS);
    assert_eq!(actions.iter().count(), 0);
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "too many actions")]
fn too_many_actions_are_a_fault() {
    let mut actions = Actions::new();
    for _ in 0..=MAX_ACTIONS {
        actions.push(Action::CommandReply(ReplySlot::new(0, 0)));
    }
}

#[test]
fn short_texts_are_never_cut() {
    assert_eq!(ShortStr::<4>::new("abcd").unwrap().as_str(), "abcd");
    assert_eq!(ShortStr::<4>::new("abcde"), None);
    assert_eq!(ShortStr::<4>::new("abé").unwrap().as_str(), "abé");
    assert_eq!(ShortStr::<255>::new(&"x".repeat(256)), None);
}

#[test]
fn stored_reply_reads_back_whole() {
    for (framed, more) in [(true, false), (false, true)] {
        let stored = ReplyText {
            to: Origin::Application,
            text: ShortStr::new("> 1").unwrap(),
            framed,
            more,
        };
        let reply = CommandReply {
            to: Origin::Application,
            text: "> 1",
            framed,
            more,
        };
        assert_eq!(stored.as_reply(), reply);
    }
}

/// One macro makes the enum and the list, so neither can have a reason that the other lacks.
/// `reason as usize` finds the counter of a reason.
#[test]
fn every_drop_reason_has_a_counter() {
    let mut counters = Counters::default();
    for (place, reason) in DropReason::ALL.iter().enumerate() {
        assert_eq!(*reason as usize, place, "{reason:?}");
        counters.dropped[*reason as usize] += 1;
    }
    assert_eq!(counters.dropped, [1; DropReason::COUNT]);
}

/// A text packet has four bytes of time and one of flags before the text.
#[test]
fn longest_reply_fills_a_packet() {
    assert_eq!(MAX_COMMAND_REPLY, 159);
    assert_eq!(4 + 1 + ReplyText::MAX, MAX_DATAGRAM);
}

/// Callers copy each action out of the list.
#[test]
fn actions_are_small_copies() {
    const fn copy<T: Copy>() {}
    copy::<Action>();
    assert_eq!(size_of::<Action>(), 48);
}

#[test]
fn passwords_are_hidden() {
    let password = StoredPassword::new("secret").unwrap();
    assert_eq!(format!("{password:?}"), "StoredPassword(..)");
    assert_eq!(password.reveal(), "secret");
    assert_eq!(StoredPassword::new(""), None);
}

/// The numbers in `src/helpers/sensors/LPPDataHelpers.h:5`.
#[test]
fn telemetry_codes_match_stock() {
    let gps = Location {
        position: Position::default(),
        altitude: 0.0,
    };
    for (reading, code) in [
        (Reading::Analog(0.0), 2),
        (Reading::Generic(0), 100),
        (Reading::Presence(true), 102),
        (Reading::Temperature(0.0), 103),
        (Reading::Humidity(0.0), 104),
        (Reading::Pressure(0.0), 115),
        (Reading::Voltage(0.0), 116),
        (Reading::Current(0.0), 117),
        (Reading::Percentage(0), 120),
        (Reading::Altitude(0.0), 121),
        (Reading::Distance(0.0), 130),
        (Reading::Gps(gps), 136),
    ] {
        assert_eq!(reading.kind().code(), code, "{reading:?}");
        assert_eq!(reading.kind() as u8, code, "{reading:?}");
    }
}

#[test]
fn uptime_is_rounded_up_and_never_zero() {
    let at = |us| Uptime::at(Instant::from_micros(us)).as_secs();
    assert_eq!(
        [0, 1, 1_000_000, 1_000_001, u64::MAX].map(at),
        [1, 1, 1, 2, u32::MAX]
    );
}
