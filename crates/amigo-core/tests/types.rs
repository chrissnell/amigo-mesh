use amigo_core::config::CodeContact;
use amigo_core::event::{
    Action, Actions, CommandReply, Delivery, DeliveryBody, Location, Reading, Sender,
};
use amigo_core::limits::{
    MAX_ACTIONS, MAX_COMMAND_REPLY, MAX_TABLE_BYTES, PENDING_REPLIES, SENSOR_NAME, SENSOR_SETTINGS,
    SENSOR_VALUE,
};
use amigo_core::{
    ChannelRow, ClientEntry, ClientRole, ContactEntry, ContactFlags, CoreResources, Counters,
    DropReason, IdentitySlot, InboxKind, InboxRow, InboxSender, InboxState, Link, LocalOrigin,
    NeighbourRow, Origin, PeerId, PendingReply, Permissions, Port, RegionChoice, RegionId,
    RegionRow, ReplySlot, ReplyText, RowStore, RxRow, SeenRow, SentRow, ShortBytes, ShortStr, Slot,
    StoredPassword, TimeSource, Trust, TxRow, Uptime,
};
use amigo_proto::build::MAX_DATAGRAM;
use amigo_proto::{NodeType, PathHashSize, PathRef, Position, PublicKey};
use amigo_radio::{Db, Dbm, Instant};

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
    assert_eq!(Delivery::EMPTY.link, None);
    assert_eq!(CommandReply::EMPTY.text, "");
}

/// Reading needs no `&mut`, and finds the same as through [`RowStore::rows`].
#[test]
fn store_is_read_without_rows() {
    let mut store = RowStore::<u8, 2>::new();
    assert_eq!(store.get(Slot::new(0, 0)), None, "free, never used");
    let old = store.rows().put(0, 7).unwrap();
    assert_eq!(store.get(old), Some(&7));
    assert_eq!(store.rows().take(old), Some(7));
    assert_eq!(store.get(old), None, "free again");
    assert_eq!(
        store.get(Slot::new(0, 1)),
        None,
        "free, with its generation"
    );
    let new = store.rows().put(0, 8).unwrap();
    assert_eq!(store.get(old), None, "stale");
    assert_eq!(store.get(new), Some(&8));
    assert_eq!(store.get(Slot::new(2, 0)), None, "no such row");
}

const KEYS: [PublicKey; 2] = [PublicKey([0xE0; 32]), PublicKey([0x4E; 32])];

/// What the core makes of a row. It names every peer, so a new kind does not compile here.
fn deliver(row: &InboxRow) -> Delivery<'_> {
    let from = match row.from {
        InboxSender::Peer(PeerId::Own(slot)) => Sender::Own(slot, KEYS[slot as usize]),
        InboxSender::Peer(PeerId::Contact(id)) => Sender::Contact(id, PublicKey([1; 32])),
        InboxSender::Peer(PeerId::Client(id)) => Sender::Client(id, PublicKey([2; 32])),
        InboxSender::Claimed => Sender::Claimed(row.data.as_slice()),
        InboxSender::Unknown => Sender::Unknown,
    };
    Delivery {
        identity: row.identity,
        link: row.link,
        trust: row.trust,
        from,
        body: DeliveryBody::Text(row.data.as_slice()),
        reply: row.reply,
        ..Delivery::EMPTY
    }
}

/// From the relay to the endpoint of the same node, without a link.
#[test]
fn own_identity_is_a_sender() {
    let mut store = RowStore::<InboxRow, 2>::new();
    let row = |from, link| InboxRow {
        state: InboxState::Delivered,
        identity: IdentitySlot::Endpoint,
        link,
        trust: Trust::Contact,
        from,
        channel: None,
        kind: InboxKind::Text,
        sent_at: None,
        tag: 0,
        snr: Db(0),
        rssi: Dbm(0),
        hops: 0,
        flooded: false,
        admin_session: false,
        reply: None,
        name_len: 0,
        data: ShortBytes::new(b"battery low").unwrap(),
    };
    let own = InboxSender::Peer(PeerId::Own(IdentitySlot::Relay));
    let contact = InboxSender::Peer(PeerId::Contact(Slot::new(0, 0)));
    let own = store.rows().put(0, row(own, None)).unwrap();
    let other = store.rows().put(1, row(contact, Some(Link::LORA))).unwrap();

    let delivery = deliver(store.get(own).unwrap());
    let [endpoint, relay] = KEYS;
    assert_eq!(delivery.from, Sender::Own(IdentitySlot::Relay, relay));
    assert_eq!(delivery.link, None);
    assert!(format!("{delivery:?}").contains("Own(Relay, "));

    let heard = [own, other].map(|slot| deliver(store.get(slot).unwrap()));
    let from = |sender| heard.iter().filter(|d| d.from == sender).count();
    assert_eq!(from(Sender::Own(IdentitySlot::Relay, relay)), 1);
    assert_eq!(from(Sender::Own(IdentitySlot::Endpoint, endpoint)), 0);
    assert_eq!(
        from(Sender::Contact(Slot::new(0, 0), PublicKey([1; 32]))),
        1
    );
    let on_air = heard.iter().filter(|d| d.link == Some(Link::LORA)).count();
    assert_eq!(on_air, 1);
}

/// Everything about the request that a late answer still needs.
#[test]
fn pending_reply_keeps_the_way_back() {
    let hops = [1, 2, 3, 4];
    let reply = PendingReply {
        peer: PeerId::Client(Slot::new(4, 1)),
        identity: IdentitySlot::Relay,
        link: Some(Link::LORA),
        port: Port(300),
        tag: 9,
        limit: 157,
        until: Instant::from_micros(8_000_000),
        flooded: Some(PathRef::parse(0x42, &hops).unwrap().into()),
        region: RegionChoice::Named(RegionId(3)),
        hash_size: PathHashSize::Two,
        want_reply: true,
    };
    let mut store = RowStore::<PendingReply, PENDING_REPLIES>::new();
    let slot = store.rows().put(3, reply.clone()).unwrap();
    assert_eq!(store.get(slot), Some(&reply));
    store.rows().take(slot).unwrap();
    assert_eq!(store.get(slot), None, "answered once");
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
fn cut_text_keeps_whole_characters() {
    let cut = |text| ShortStr::<4>::cut(text).as_str().to_owned();
    assert_eq!(cut(""), "");
    assert_eq!(cut("abcd"), "abcd");
    assert_eq!(cut("abcde"), "abcd");
    assert_eq!(cut("abcé"), "abc");
    assert_eq!(cut("éé€"), "éé");
    assert_eq!(ShortStr::<2>::cut("€").as_str(), "");
}

#[test]
fn name_of_a_contact_in_code_fits_in_an_advert() {
    let name = "x".repeat(32).leak();
    let new = |name| CodeContact::new(name, PublicKey([0; 32]), NodeType::CHAT, ContactFlags(0));
    assert_eq!(new(&name[..31]).name.len(), 31);
    assert!(std::panic::catch_unwind(|| new(name)).is_err());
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
