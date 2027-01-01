//! `Debug` output ends up in logs, so it must not show messages, commands or passwords.

use std::fmt::Debug;

use amigo_core::config::{BoardLimits, CodeChannel, CodeContact, Profile, StartKind};
use amigo_core::event::{
    Body, ChannelEdit, CommandReply, ContactMeta, Delivery, DeliveryBody, Destination, Edit, Event,
    RecordRef, RecordValue, ReplyRequest, SendOptions, SendRequest, Sender, TelemetryUpdate,
};
use amigo_core::settings::{Rules, SettingOf};
use amigo_core::types::{
    InboxKind, InboxSender, InboxState, ReplyText, RxWait, TxExpects, TxOwner, TxState,
};
use amigo_core::{
    BootState, ChannelId, ChannelKeyLen, ChannelRow, ClockMark, ContactFlags, EditToken, EpochSecs,
    IdentitySlot, InboxRow, Link, LocalOrigin, NodeConfig, Origin, Port, QuestionId, RegionChoice,
    ReplyHandle, RowStore, RxRow, SendToken, Setting, Settings, SettingsChange, ShortBytes,
    ShortStr, Slot, Trust, TxRow,
};
use amigo_proto::{
    AckCode, ChannelHash, NodeType, PacketHash, PublicKey, SharedSecret, TraceHashSize,
};
use amigo_radio::{Db, Dbm, Duration, Hertz, Instant, RadioState};

const MARK: &str = "marker-text";
const BYTES: &[u8] = MARK.as_bytes();
const RELAY: IdentitySlot = IdentitySlot::Relay;

/// Fails if the text is there, or its bytes as numbers.
fn check(value: &dyn Debug) {
    let bytes = format!("{BYTES:?}");
    let numbers = bytes.trim_matches(['[', ']']);
    // The long form has each number on a line of its own.
    for text in [format!("{value:?}"), format!("{value:#?}")] {
        let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(!text.contains(MARK), "{text}");
        assert!(!joined.contains(numbers), "{text}");
    }
}

const PASSWORDS: [Setting<'static>; 3] = [
    SettingOf::AdminPassword(RELAY, MARK),
    SettingOf::GuestPassword(RELAY, MARK),
    SettingOf::ReadOnlyPassword(RELAY, MARK),
];

/// The key starts with the text too.
const CHANNEL: ChannelEdit<'static> = ChannelEdit::Set {
    row: None,
    name: MARK,
    secret: &SharedSecret(*b"marker-text.....marker-text....."),
    key_len: ChannelKeyLen::Bytes32,
};

fn bodies() -> [Body<'static>; 7] {
    let port = Port(300);
    [
        Body::Text(BYTES),
        Body::Command(BYTES),
        Body::Port {
            port,
            bytes: BYTES,
            want_reply: true,
        },
        Body::Signed {
            port,
            bytes: BYTES,
            want_reply: true,
        },
        Body::ChannelData {
            data_type: 0xFF00,
            port: Some(port),
            bytes: BYTES,
        },
        Body::Request {
            kind: 3,
            bytes: BYTES,
        },
        Body::Login { password: BYTES },
    ]
}

fn events() -> Vec<Event<'static>> {
    let mut events = vec![
        Event::Received {
            link: Link::LORA,
            bytes: BYTES,
            snr: Db(0),
            rssi: Dbm(0),
            airtime: Duration::ZERO,
        },
        Event::Reply(ReplyRequest {
            to: ReplyHandle {
                row: Slot::new(0, 0),
                identity: RELAY,
                limit: 9,
            },
            bytes: BYTES,
        }),
        Event::Command {
            from: LocalOrigin::Usb,
            line: MARK,
        },
        Event::Telemetry(TelemetryUpdate::SensorSetting {
            name: "token",
            value: MARK,
        }),
        Event::Edit {
            token: EditToken(1),
            edit: Edit::Settings(SettingsChange(&PASSWORDS)),
        },
        Event::Edit {
            token: EditToken(1),
            edit: Edit::Channel(CHANNEL),
        },
        Event::Answer {
            question: QuestionId(1),
            text: Ok(MARK),
        },
    ];
    events.extend(bodies().map(|body| {
        Event::Send(SendRequest {
            token: SendToken(1),
            from: RELAY,
            to: Destination::Neighbours,
            body,
            options: SendOptions::default(),
        })
    }));
    events
}

#[test]
fn the_check_finds_a_leak() {
    for leak in [&MARK as &dyn Debug, &BYTES] {
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(leak))).is_err());
    }
}

#[test]
fn events_hide_their_contents() {
    for event in events() {
        check(&event);
    }
    for body in bodies() {
        check(&body);
    }
    check(&CHANNEL);
    let answer = Event::Answer {
        question: QuestionId(1),
        text: Ok(MARK),
    };
    assert_eq!(
        format!("{answer:?}"),
        "Answer { question: QuestionId(1), text: Ok(11 bytes) }"
    );
    let text = format!("{:?}", Body::Text(BYTES));
    assert_eq!(text, "Text(11 bytes)");
    assert_eq!(format!("{:?}", Body::Login { password: BYTES }), "Login");
}

#[test]
#[cfg(feature = "record")]
fn owned_events_hide_their_contents() {
    use amigo_core::event::owned::{
        OwnedBody, OwnedChannelEdit, OwnedEdit, OwnedEvent, OwnedTelemetryUpdate,
    };
    check(&OwnedChannelEdit::from(CHANNEL));
    for event in events() {
        check(&OwnedEvent::from(event));
        if let Event::Telemetry(update) = event {
            check(&OwnedTelemetryUpdate::from(update));
        }
        if let Event::Edit { edit, .. } = event {
            check(&OwnedEdit::from(edit));
        }
    }
    for body in bodies() {
        check(&OwnedBody::from(body));
    }
}

#[test]
fn settings_hide_passwords() {
    for setting in PASSWORDS {
        check(&setting);
        check(&setting.map(|text| String::from(*text)));
    }
    check(&SettingsChange(&PASSWORDS));
    let name: Setting<'_> = SettingOf::Name(RELAY, "hill");
    assert_eq!(format!("{name:?}"), "Name(Relay, \"hill\")");
}

#[test]
fn deliveries_and_replies_hide_their_contents() {
    let port = Port(300);
    for body in [
        DeliveryBody::Text(BYTES),
        DeliveryBody::RoomText {
            author: [0; 4],
            text: BYTES,
        },
        DeliveryBody::CommandReply(BYTES),
        DeliveryBody::Port { port, bytes: BYTES },
        DeliveryBody::ChannelData {
            data_type: 1,
            port: None,
            bytes: BYTES,
        },
        DeliveryBody::Response {
            tag: 1,
            bytes: BYTES,
            more: false,
        },
        DeliveryBody::Raw(BYTES),
        DeliveryBody::Discovered {
            node_type: NodeType::CHAT,
            key: PublicKey([0; 32]),
            name: BYTES,
            position: None,
            their_snr: None,
        },
    ] {
        check(&Delivery {
            from: Sender::Claimed(BYTES),
            body,
            ..Delivery::EMPTY
        });
    }
    check(&CommandReply {
        text: MARK,
        ..CommandReply::EMPTY
    });
    check(&ReplyText {
        to: Origin::Usb,
        text: ShortStr::new(MARK).unwrap(),
        framed: true,
        more: false,
    });
}

/// The key of a channel like `#name` follows from its name.
#[test]
fn names_of_channels_and_contacts_are_hidden() {
    const SECRET: SharedSecret = SharedSecret(*b"marker-text.....marker-text.....");
    const CHANNELS: &[CodeChannel] = &[CodeChannel {
        name: MARK,
        secret: SECRET,
        key_len: ChannelKeyLen::Bytes16,
    }];
    const CONTACTS: &[CodeContact] = &[CodeContact::new(
        MARK,
        PublicKey([0; 32]),
        NodeType::CHAT,
        ContactFlags::FAVOURITE,
    )];
    check(&CHANNELS);
    check(&CONTACTS);
    let config = NodeConfig {
        profile: Profile::Companion,
        relay_allowed: false,
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(0),
            max_frequency: Hertz(0),
            min_power: Dbm(0),
            max_power: Dbm(0),
            default_power: Dbm(0),
            fem_rx_gain: false,
            fem_tx_gain: false,
            adc_multiplier: false,
        },
        settings: &PASSWORDS,
        channels: CHANNELS,
        signers: &[],
        contacts: CONTACTS,
        version: "",
        board_name: "",
        build_date: "",
        build_time: EpochSecs(0),
    };
    check(&config);
    check(&BootState {
        config,
        settings: Settings::new(Rules::new(&config, true)),
        keys: [None, None],
        keys_created: [EpochSecs(0); 2],
        clock_mark: ClockMark::default(),
        time: None,
        airtime: None,
        radio: RadioState::Starting,
        start: StartKind::PowerOn,
        sleep: None,
        signers_lost: false,
        random: true,
    });

    let row = ChannelRow {
        secret: SECRET,
        key_len: ChannelKeyLen::Bytes16,
        hash: ChannelHash([0]),
        name: ShortStr::new(MARK).unwrap(),
    };
    check(&row);
    check(&RecordValue::Channel(ChannelId(0), &row));
    check(&RecordRef::Channels {
        rows: &[Some(row.clone())],
        changed: Some((ChannelId(0), Some(&row))),
    });
    let meta = ContactMeta {
        key: PublicKey([0; 32]),
        node_type: NodeType::CHAT,
        name: BYTES,
        position: None,
    };
    check(&meta);
    check(&RecordRef::ContactMeta(Some(meta)));
}

#[test]
fn rows_hide_their_contents() {
    let inbox = InboxRow {
        state: InboxState::Delivered,
        identity: RELAY,
        link: Some(Link::LORA),
        trust: Trust::Contact,
        from: InboxSender::Claimed,
        channel: Some(ChannelId(0)),
        kind: InboxKind::Trace {
            hash_size: TraceHashSize::One,
        },
        sent_at: None,
        tag: 0,
        snr: Db(0),
        rssi: Dbm(0),
        hops: 0,
        flooded: false,
        admin_session: false,
        reply: None,
        name_len: 0,
        data: ShortBytes::new(BYTES).unwrap(),
    };
    check(&inbox);
    let mut store = RowStore::<_, 1>::new();
    let mut rows = store.rows();
    rows.put(0, inbox);
    check(&rows);
    check(&store);

    check(&TxRow {
        state: TxState::Preparing {
            not_before: Instant::from_micros(0),
        },
        owner: TxOwner::Reply,
        link: Link::LORA,
        priority: 0,
        order: 0,
        peer: None,
        region: RegionChoice::None,
        attempt: 0,
        attempts_left: 0,
        auto_route: true,
        expects: TxExpects::Nothing,
        deadline: None,
        acks: [const { AckCode([0; 4]) }; 4],
        bytes: ShortBytes::new(BYTES).unwrap(),
    });
    check(&RxRow {
        link: None,
        wait: RxWait::Internal,
        order: 0,
        hash: PacketHash([0; 8]),
        snr: Db(0),
        rssi: Dbm(0),
        frame: ShortBytes::new(BYTES).unwrap(),
    });
}

/// The longest packet of ours still fits while it is not encrypted yet.
#[test]
fn draft_has_room_for_the_longest_path() {
    let (header, codes, path_len, path, plain) = (1, 4, 1, 64, 184);
    let longest = vec![0; header + codes + path_len + path + plain];
    let row = ShortBytes::<{ amigo_radio::MAX_FRAME }>::new(&longest).unwrap();
    assert_eq!(row.as_slice(), longest);
    assert_eq!(
        ShortBytes::<{ amigo_radio::MAX_FRAME }>::new(&[0; 256]),
        None
    );
}
